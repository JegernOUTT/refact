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
    /// The Hooks-panel owner the engine captured when it started this invocation. Never sent to
    /// hooks, and nothing in the payload (`session_id`, `project_dir`) stands in for it.
    #[serde(skip)]
    activity_owner: Option<HookActivityOwner>,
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
            activity_owner: None,
        }
    }

    /// Credits this event to the owner the engine captured for the invocation; `None` keeps it
    /// in the global hook log only.
    pub fn credited_to(mut self, owner: Option<HookActivityOwner>) -> Self {
        self.activity_owner = owner;
        self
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
        CommandSource::BuiltinRefact
        | CommandSource::GlobalAgents
        | CommandSource::ProjectAgents(_)
        | CommandSource::LentByEditor(_)
        | CommandSource::AdditionalSkills {
            ..
        } => HookTrust::UntrustedProject,
    }
}

pub fn source_label(source: &CommandSource) -> String {
    match source {
        CommandSource::GlobalClaude => "global .claude".to_string(),
        CommandSource::GlobalRefact => "global refact".to_string(),
        CommandSource::ProjectClaude(root) => format!("project .claude {}", root.display()),
        CommandSource::ProjectRefact(root) => format!("project refact {}", root.display()),
        CommandSource::InstalledPlugin(name) => format!("installed plugin {name}"),
        CommandSource::BuiltinRefact
        | CommandSource::GlobalAgents
        | CommandSource::ProjectAgents(_)
        | CommandSource::LentByEditor(_)
        | CommandSource::AdditionalSkills {
            ..
        } => "skill-only source".to_string(),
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

/// The Hooks-panel owner of an engine-run hook event: a snapshot of the scope binding of the chat
/// owner that started the invocation, taken from that owner's own session before any hook runs.
/// A request cannot supply one: it is never serialized or deserialized and only core builds it.
/// An event without an owner (the stateless `/v1/tools-execute` path among them) is recorded in
/// the global hook log only. Turning the snapshot into a project reads the filesystem, so it waits
/// until a record is credited to a panel and happens once, shared by every clone.
#[derive(Clone, Debug)]
pub struct HookActivityOwner(Arc<CapturedOwner>);

#[derive(Debug)]
struct CapturedOwner {
    scope: crate::yaml_configs::mode_scope::ScopeBinding,
    project: OnceLock<Option<String>>,
    #[cfg(test)]
    resolutions: std::sync::atomic::AtomicUsize,
}

impl HookActivityOwner {
    /// Snapshots the scope binding of the engine's own session (taken under its lock). Nothing is
    /// resolved here.
    pub(crate) fn capture(scope: crate::yaml_configs::mode_scope::ScopeBinding) -> Self {
        Self(Arc::new(CapturedOwner {
            scope,
            project: OnceLock::new(),
            #[cfg(test)]
            resolutions: Default::default(),
        }))
    }

    /// The owner's project: its scope resolved (a worktree in the project it is registered to) and
    /// normalized as the workspace's project dirs are. Resolved on first use, once for all clones.
    fn project(&self, gcx: &crate::global_context::GlobalContext) -> Option<&str> {
        self.0
            .project
            .get_or_init(|| {
                #[cfg(test)]
                self.0.resolutions.fetch_add(1, Ordering::Relaxed);
                let scope = self.0.scope.resolve(gcx);
                let mappings =
                    crate::files_correction::registered_worktree_path_mappings(&gcx.cache_dir);
                normalized_root(scope.root()?, &mappings)
            })
            .as_deref()
    }

    /// How many times this owner, with all its clones, resolved its project.
    #[cfg(test)]
    pub(crate) fn resolutions(&self) -> usize {
        self.0.resolutions.load(Ordering::Relaxed)
    }

    /// The project a credited record of this owner goes to, resolving it as that record would.
    #[cfg(test)]
    pub(crate) fn resolved_project(
        &self,
        gcx: &crate::global_context::GlobalContext,
    ) -> Option<String> {
        self.project(gcx).map(str::to_owned)
    }
}

fn normalized_root(
    root: &Path,
    mappings: &[crate::files_correction::RegisteredWorktreePathMapping],
) -> Option<String> {
    crate::files_correction::normalize_path_for_unscoped_root_selection(root, mappings)
        .map(|root| root.to_string_lossy().into_owned())
}

/// The hooks whose answers count in `project`'s panel: a global hook's for any project, a project
/// hook's only in its own root (a worktree of it included). `load_mappings` reads the worktree
/// mappings; it runs only when a project hook ran, and each distinct root is normalized once.
fn counted_hooks(
    configs: &[HookConfig],
    project: &str,
    load_mappings: impl Fn() -> crate::files_correction::WorktreePathMappings,
) -> Vec<usize> {
    let mut mappings = None;
    let mut roots: HashMap<&Path, bool> = HashMap::new();
    (0..configs.len())
        .filter(|&i| match &configs[i].source {
            CommandSource::ProjectClaude(root) | CommandSource::ProjectRefact(root) => {
                *roots.entry(root.as_path()).or_insert_with(|| {
                    let mappings = mappings.get_or_insert_with(&load_mappings);
                    normalized_root(root, mappings).as_deref() == Some(project)
                })
            }
            _ => true,
        })
        .collect()
}

/// Records an event no hook answered (a recursion stop) in the global hook log and in its
/// owner's catalog.
fn record_event_activity(
    app: &AppState,
    owner: Option<&HookActivityOwner>,
    record: HookActivityRecord,
) {
    if let Some(project) = owner.and_then(|owner| owner.project(&app.gcx)) {
        crate::ext::hooks_catalog::record_hook_activity(&app.gcx, project, record.clone());
    }
    hook_activity().record(record);
}

/// Records what the control hooks of one event answered: the folded verdict in the global hook
/// log, and in the owner's catalog only the hooks that count there, with the verdict they reach.
/// A verdict no hook decided (the engine refusing a stale prompt-hook pass) is the owner's own.
fn record_control_activity(
    app: &AppState,
    owner: Option<&HookActivityOwner>,
    event: &HookEvent,
    tool: Option<&str>,
    configs: &[HookConfig],
    outcomes: &[ControlOutcome],
    trusted: &[String],
    decision: &ControlDecision,
) {
    let engine_verdict =
        decision.decided_by.is_none() && !matches!(decision.verdict, ControlVerdict::Allow);
    let credited = owner
        .filter(|_| !configs.is_empty() || engine_verdict)
        .and_then(|owner| owner.project(&app.gcx));
    if let Some(project) = credited {
        let counted = counted_hooks(configs, project, || {
            crate::files_correction::registered_worktree_path_mappings(&app.gcx.cache_dir)
        });
        if !counted.is_empty() || engine_verdict {
            let configs: Vec<HookConfig> = counted.iter().map(|&i| configs[i].clone()).collect();
            let outcomes: Vec<ControlOutcome> =
                counted.iter().map(|&i| outcomes[i].clone()).collect();
            let decision = if engine_verdict {
                ControlDecision {
                    verdict: decision.verdict.clone(),
                    decided_by: None,
                }
            } else {
                resolve_control_decision(&outcomes)
            };
            let record = control_activity(event, tool, &configs, &outcomes, trusted, &decision);
            crate::ext::hooks_catalog::record_hook_activity(&app.gcx, project, record);
        }
    }
    hook_activity().record(control_activity(
        event, tool, configs, outcomes, trusted, decision,
    ));
}

/// Records what the observation hooks of one event did: all of it in the global hook log, and in
/// the owner's catalog only the hooks that count there.
fn record_observation_activity(
    app: &AppState,
    owner: Option<&HookActivityOwner>,
    event: &HookEvent,
    tool: Option<&str>,
    configs: &[HookConfig],
    outcomes: &[ObservationOutcome],
    trusted: &[String],
) {
    let credited = owner
        .filter(|_| !configs.is_empty())
        .and_then(|owner| owner.project(&app.gcx));
    if let Some(project) = credited {
        let counted = counted_hooks(configs, project, || {
            crate::files_correction::registered_worktree_path_mappings(&app.gcx.cache_dir)
        });
        if !counted.is_empty() {
            let configs: Vec<HookConfig> = counted.iter().map(|&i| configs[i].clone()).collect();
            let outcomes: Vec<ObservationOutcome> =
                counted.iter().map(|&i| outcomes[i].clone()).collect();
            let record = observation_activity(event, tool, &configs, &outcomes, trusted);
            crate::ext::hooks_catalog::record_hook_activity(&app.gcx, project, record);
        }
    }
    hook_activity().record(observation_activity(
        event, tool, configs, outcomes, trusted,
    ));
}

/// Drops the compiled hooks so the next tool call reads the hooks files again.
pub async fn invalidate_hooks_cache() {
    if let Some(cache) = HOOKS_CACHE.get() {
        *cache.write().await = None;
    }
}

#[cfg(any(test, feature = "test-support"))]
/// Every test that configures hooks or asserts hook activity must use `#[serial_test::serial(permission_decision_hooks)]` and call this first.
pub fn clear_hook_cache_for_tests() {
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
    let ext_dirs = hook_ext_dirs(app).await;
    let compiled = get_compiled_hooks_from_ext_dirs(&ext_dirs).await;
    let configs: Vec<HookConfig> = compiled.iter().map(|hook| hook.config.clone()).collect();
    build_hook_surface(&configs, &hooks, hook_activity().recent(limit))
}

pub(crate) async fn read_hook_registrations(app: AppState) -> Vec<HookRegistration> {
    let hooks = app.gcx.hooks_config.clone();
    let ext_dirs = hook_ext_dirs(app).await;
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
        CommandSource::BuiltinRefact
        | CommandSource::InstalledPlugin(_)
        | CommandSource::GlobalAgents
        | CommandSource::ProjectAgents(_)
        | CommandSource::LentByEditor(_)
        | CommandSource::AdditionalSkills {
            ..
        } => false,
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

/// The extension dirs hooks load from. Tests never read the developer's home: its hooks would
/// run inside the tests (prompt hooks skip it the same way).
async fn hook_ext_dirs(app: AppState) -> ExtDirs {
    let mut dirs = get_ext_dirs(app).await;
    if crate::test_mode::active() {
        let home = home::home_dir().map(|home| home.join(".claude"));
        dirs.global_dirs.retain(|dir| Some(dir) != home.as_ref());
    }
    dirs
}

async fn matching_hooks(
    app: AppState,
    event: &HookEvent,
    tool_name: Option<&str>,
    trusted_projects: &[String],
) -> Vec<HookConfig> {
    let ext_dirs = hook_ext_dirs(app).await;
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
    /// The project path named another directory by the time the cwd was pinned.
    ProjectMoved,
    StaleScope,
    Cancelled,
}

impl std::fmt::Display for PromptHookCaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingCheckout => "prompt hook checkout directory is missing",
            Self::UnresolvedRegistration => "prompt hook worktree registration is unresolved",
            Self::ProjectMoved => {
                "the chat's project directory changed while its prompt hooks were read"
            }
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
}

pub(crate) struct PromptHookView {
    cancellation: PromptHookCancellation,
    shutdown: CancellationToken,
    config: HooksConfig,
    hooks: Vec<HookConfig>,
    evidence: Arc<PromptHookEvidence>,
    project: String,
}

/// The scope a captured hook set runs in. The hook set itself is the committed policy for its
/// Send, so config saves and workspace or registry changes elsewhere do not void it.
struct PromptHookEvidence {
    cwd: Option<PromptHookCwd>,
    checkout: Option<PromptHookCheckout>,
}

/// This chat's own worktree checkout, which must stay registered to its source in the registry
/// the engine keeps for that source.
struct PromptHookCheckout {
    root: PathBuf,
    source: PathBuf,
    registry: PathBuf,
}

#[derive(Default)]
struct PromptHookScope {
    cwd: Option<PathBuf>,
    checkout: Option<PromptHookCheckout>,
}

/// The pinned cwd's identity. No handle is kept: one is reopened right before each launch.
struct PromptHookCwd {
    requested: PathBuf,
    canonical: PathBuf,
    identity: HookPathIdentity,
}

struct PromptHookMetadata {
    files: Vec<(PathBuf, Option<HookConfigFingerprint>)>,
    hooks: Vec<HookConfig>,
}

/// One config file's contribution to a hook set.
#[derive(Clone)]
struct PromptHookFile {
    stamp: Option<HookConfigFingerprint>,
    hooks: Vec<HookConfig>,
}

const MAX_COMMITTED_HOOK_FILES: usize = 256;

pub struct PromptHookMetadataCache {
    entries: Mutex<(u64, HashMap<Option<PathBuf>, Arc<PromptHookMetadata>>)>,
    /// The hooks each config path last committed, with the order of the observation that
    /// committed them; kept across invalidations.
    committed: Mutex<HashMap<PathBuf, (u64, PromptHookFile)>>,
    global_claude: Mutex<Option<PathBuf>>,
    wake: tokio::sync::Notify,
}

impl Default for PromptHookMetadataCache {
    fn default() -> Self {
        // Tests never read the developer's home; they inject a global dir when they need one.
        let home = home::home_dir().filter(|_| !crate::test_mode::active());
        Self {
            entries: Mutex::default(),
            committed: Mutex::default(),
            global_claude: Mutex::new(home.map(|home| home.join(".claude"))),
            wake: tokio::sync::Notify::new(),
        }
    }
}

impl PromptHookMetadataCache {
    pub fn global_claude(&self) -> Option<PathBuf> {
        self.global_claude
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn set_global_claude(&self, dir: Option<PathBuf>) {
        *self.global_claude.lock().unwrap() = dir;
        self.changed();
    }

    pub(crate) fn changed(&self) {
        if let Ok(mut data) = self.entries.lock() {
            data.0 = data.0.wrapping_add(1);
            data.1.clear();
        }
        self.wake.notify_one();
    }

    fn get_or_load(
        &self,
        project: Option<&Path>,
        config: &HooksConfig,
        config_dir: &Path,
        claude: Option<PathBuf>,
    ) -> Result<Arc<PromptHookMetadata>, &'static str> {
        let project = project.map(Path::to_path_buf);
        let generation = {
            let data = self.entries.lock().map_err(|_| STALE_PROMPT_HOOK_SCOPE)?;
            if let Some(snapshot) = data.1.get(&project) {
                return Ok(snapshot.clone());
            }
            data.0
        };
        let loaded =
            load_prompt_hook_files(project.as_deref(), config, config_dir, claude, Some(self))?;
        let loaded = Arc::new(loaded);
        let mut data = self.entries.lock().map_err(|_| STALE_PROMPT_HOOK_SCOPE)?;
        if data.0 == generation && data.1.len() < 32 {
            data.1.insert(project, loaded.clone());
        }
        Ok(loaded)
    }

    fn committed_file(&self, path: &Path) -> Option<PromptHookFile> {
        self.committed
            .lock()
            .ok()?
            .get(path)
            .map(|(_, file)| file.clone())
    }

    /// Keeps the hooks of the latest observation of `path`; an older one never replaces them.
    fn commit(&self, path: &Path, observed: u64, file: &PromptHookFile) {
        if let Ok(mut committed) = self.committed.lock() {
            if committed
                .get(path)
                .is_some_and(|(newer, _)| *newer > observed)
            {
                return;
            }
            if committed.len() >= MAX_COMMITTED_HOOK_FILES && !committed.contains_key(path) {
                committed.clear();
            }
            committed.insert(path.to_path_buf(), (observed, file.clone()));
        }
    }
}

pub(crate) fn warm_prompt_hook_at_open(
    gcx: &crate::global_context::SharedGlobalContext,
    project: Option<PathBuf>,
) {
    let gcx = gcx.clone();
    tokio::task::spawn_blocking(move || {
        if gcx.shutdown.is_cancelled() {
            return;
        }
        // Mirrors capture: a pinned project is used whether or not it is a workspace folder.
        let root = match project {
            Some(project) => Some(dunce::canonicalize(&project).unwrap_or(project)),
            None => {
                let folders = &gcx.documents_state.workspace_folders;
                let workspace = folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
                crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, &workspace)
                    .into_iter()
                    .next()
            }
        };
        let claude = gcx.prompt_hook_metadata.global_claude();
        let _ = gcx.prompt_hook_metadata.get_or_load(
            root.as_deref(),
            &gcx.hooks_config,
            &gcx.config_dir,
            claude,
        );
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
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            let _ = tokio::task::spawn_blocking(move || {
                let roots = gcx
                    .documents_state
                    .workspace_folders
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let roots = crate::files_correction::project_dirs_for_unscoped_paths(
                    &gcx.cache_dir,
                    &roots,
                );
                let claude = gcx.prompt_hook_metadata.global_claude();
                for project in std::iter::once(None)
                    .chain(roots.iter().map(|root| Some(root.as_path())))
                    .take(32)
                {
                    let _ = gcx.prompt_hook_metadata.get_or_load(
                        project,
                        &gcx.hooks_config,
                        &gcx.config_dir,
                        claude.clone(),
                    );
                }
            })
            .await;
        }
    });
}

fn load_prompt_hook_files(
    project_root: Option<&Path>,
    config: &HooksConfig,
    config_dir: &Path,
    global_claude: Option<PathBuf>,
    committed: Option<&PromptHookMetadataCache>,
) -> Result<PromptHookMetadata, &'static str> {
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
                let file = read_prompt_hook_file(&path, claude, &source, committed)?;
                hooks.extend(file.hooks.iter().cloned());
                files.push((path, file.stamp));
            }
        }
    }
    Ok(PromptHookMetadata {
        files,
        hooks,
    })
}

/// One config file's hooks, committed for its path unless a later observation of it already
/// committed newer ones.
fn read_prompt_hook_file(
    path: &Path,
    claude: bool,
    source: &CommandSource,
    committed: Option<&PromptHookMetadataCache>,
) -> Result<PromptHookFile, &'static str> {
    let (file, observed) = settle_prompt_hook_file(path, claude, source, committed)?;
    if let (Some(cache), Some(observed)) = (committed, observed) {
        #[cfg(test)]
        prompt_hook_launch_fixture::config_phase(
            path,
            prompt_hook_launch_fixture::ConfigPhase::Commit,
        );
        cache.commit(path, observed, &file);
    }
    Ok(file)
}

/// A consistent copy of the version on disk when the file was opened, with the order of the
/// observation that may commit it. A torn read stands in with this path's committed hooks only
/// when they are the version it started on.
fn settle_prompt_hook_file(
    path: &Path,
    claude: bool,
    source: &CommandSource,
    committed: Option<&PromptHookMetadataCache>,
) -> Result<(PromptHookFile, Option<u64>), &'static str> {
    let committed_file = || committed.and_then(|cache| cache.committed_file(path));
    let parse = |stamp, bytes| {
        let content = String::from_utf8(bytes).map_err(|_| STALE_PROMPT_HOOK_SCOPE)?;
        Ok::<_, &'static str>(PromptHookFile {
            hooks: parse_prompt_hooks(&content, claude, source)?,
            stamp: Some(stamp),
        })
    };
    let mut absence_seen = false;
    for _ in 0..HOOK_CONFIG_READ_ATTEMPTS {
        match read_hook_config_once(path)? {
            HookConfigRead::Absent(observed) => {
                // An absence must be seen twice before it replaces a committed version.
                if !absence_seen && committed_file().is_some_and(|file| file.stamp.is_some()) {
                    absence_seen = true;
                    continue;
                }
                let absent = PromptHookFile {
                    stamp: None,
                    hooks: Vec::new(),
                };
                return Ok((absent, Some(observed)));
            }
            HookConfigRead::Stable(stamp, bytes, observed) => {
                return Ok((parse(stamp, bytes)?, Some(observed)));
            }
            // A version replaced since it was opened serves this read but is never committed.
            HookConfigRead::Snapshot(stamp, bytes) => return Ok((parse(stamp, bytes)?, None)),
            HookConfigRead::Torn(start) => {
                let started_on = |file: &PromptHookFile| {
                    file.stamp
                        .as_ref()
                        .is_some_and(|stamp| stamp.version == start)
                };
                if let Some(file) = committed_file().filter(started_on) {
                    return Ok((file, None));
                }
            }
            HookConfigRead::Vanished => {}
        }
    }
    Err(STALE_PROMPT_HOOK_SCOPE)
}

/// The committed hook set: a cached snapshot while its files are unchanged, else a fresh read.
fn current_prompt_hook_metadata(
    cache: Option<&PromptHookMetadataCache>,
    project: Option<&Path>,
    config: &HooksConfig,
    config_dir: &Path,
    global_claude: Option<PathBuf>,
) -> Result<Arc<PromptHookMetadata>, &'static str> {
    if let Some(cache) = cache {
        // A cached absence still needs a freshness check: a newly added hook must run.
        let cached = cache.get_or_load(project, config, config_dir, global_claude.clone())?;
        if cached.files_current() {
            return Ok(cached);
        }
        cache.changed();
    }
    load_prompt_hook_files(project, config, config_dir, global_claude, cache).map(Arc::new)
}

impl PromptHookView {
    pub(crate) async fn capture(
        app: &AppState,
        project: Option<PathBuf>,
        checkout: Option<(PathBuf, PathBuf)>,
        cancellation: PromptHookCancellation,
    ) -> Result<Self, PromptHookCaptureError> {
        let workspace = app.workspace.documents_state.workspace_folders.clone();
        let shutdown = app.gcx.shutdown.clone();
        let config_dir = app.paths.config_dir.clone();
        let cache_dir = app.paths.cache_dir.clone();
        let global_claude = app.gcx.prompt_hook_metadata.global_claude();
        let config = app.gcx.hooks_config.clone();
        let cache = app.gcx.prompt_hook_metadata.clone();
        let view = tokio::select! {
            biased;
            _ = prompt_hook_cancelled(&cancellation, &shutdown) => return Err(PromptHookCaptureError::Cancelled),
            view = tokio::task::spawn_blocking({
                let cancellation = cancellation.clone();
                let shutdown = shutdown.clone();
                move || {
                    use crate::files_correction::project_dirs_for_unscoped_paths;
                    // Hooks run in the chat's pinned project whether or not it is still a
                    // workspace folder. Only an unpinned chat reads the workspace list.
                    let requested =
                        checkout.as_ref().map(|(_, source)| source).or(project.as_ref());
                    let hook_project = match requested {
                        Some(path) => {
                            Some(dunce::canonicalize(path).unwrap_or_else(|_| path.clone()))
                        }
                        None if config.enabled => {
                            let roots = workspace
                                .lock()
                                .map_err(|_| PromptHookCaptureError::StaleScope)?
                                .clone();
                            project_dirs_for_unscoped_paths(&cache_dir, &roots).into_iter().next()
                        }
                        None => None,
                    };
                    // Hooks are bound to the directory they are read under.
                    let project_dir = hook_project.as_deref().and_then(directory_identity);
                    let metadata = current_prompt_hook_metadata(
                        Some(&*cache),
                        hook_project.as_deref(),
                        &config,
                        &config_dir,
                        global_claude,
                    )
                    .map_err(|_| PromptHookCaptureError::StaleScope)?;
                    #[cfg(test)]
                    if let Some(project) = hook_project.as_deref() {
                        use prompt_hook_launch_fixture::{observe, Observed};
                        observe(Observed::ConfigsRead, project);
                    }
                    let attached = checkout.is_some();
                    // Resolve where a hook runs only when one applies.
                    let hook_scope = if config.enabled && !metadata.hooks.is_empty() {
                        let bound = project_dir.as_ref();
                        Self::resolve_scope(&cache_dir, project, checkout, hook_project, bound)?
                    } else {
                        PromptHookScope::default()
                    };
                    let view = Self::pinned(&metadata, config, hook_scope, cancellation, shutdown)
                        .map_err(|_| PromptHookCaptureError::StaleScope)?;
                    // A project's hooks run in that directory, not whatever its path names now.
                    let cwd = view.evidence.cwd.as_ref().map(|cwd| &cwd.identity);
                    if !attached && cwd.is_some() && cwd != project_dir.as_ref() {
                        return Err(PromptHookCaptureError::ProjectMoved);
                    }
                    Ok(view)
                }
            }) => view.map_err(|_| PromptHookCaptureError::StaleScope)??,
        };
        Ok(view)
    }

    fn resolve_scope(
        cache_dir: &Path,
        project: Option<PathBuf>,
        checkout: Option<(PathBuf, PathBuf)>,
        hook_project: Option<PathBuf>,
        project_dir: Option<&HookPathIdentity>,
    ) -> Result<PromptHookScope, PromptHookCaptureError> {
        let Some((root, source)) = checkout else {
            return Ok(PromptHookScope {
                cwd: hook_project,
                checkout: None,
            });
        };
        match fs::metadata(&root) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(PromptHookCaptureError::MissingCheckout),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(PromptHookCaptureError::MissingCheckout);
            }
            Err(_) => return Err(PromptHookCaptureError::StaleScope),
        }
        let source = dunce::canonicalize(source).map_err(|_| PromptHookCaptureError::StaleScope)?;
        let root = dunce::canonicalize(root).map_err(|_| PromptHookCaptureError::StaleScope)?;
        if project.is_some_and(|project| {
            !dunce::canonicalize(project).is_ok_and(|project| project == source)
        }) {
            return Err(PromptHookCaptureError::StaleScope);
        }
        // The source's hooks were read under one directory; it must still be the source.
        if directory_identity(&source).as_ref() != project_dir {
            return Err(PromptHookCaptureError::ProjectMoved);
        }
        // Only the registry the engine keeps for this source, in its own cache, registers it.
        // The checkout must sit directly in that directory, unless somebody else created it. They
        // are compared as directories, since canonical spellings of one directory can differ
        // (Windows keeps the verbatim prefix only on long paths); a redirected registry has no
        // identity and is refused.
        let hash = refact_worktrees::service::project_hash_for_path(&source);
        let registry = dunce::canonicalize(cache_dir.join("worktrees"))
            .map(|worktrees| worktrees.join(hash))
            .ok()
            .filter(|registry| {
                let identity = directory_identity(registry);
                let is_inside = root.parent().and_then(directory_identity) == identity;
                identity.is_some() && (is_inside || is_adopted_checkout(registry, &root))
            })
            .ok_or(PromptHookCaptureError::UnresolvedRegistration)?;
        let checkout = PromptHookCheckout {
            root: root.clone(),
            source,
            registry,
        };
        if checkout.registration() != Some(true) {
            return Err(PromptHookCaptureError::UnresolvedRegistration);
        }
        Ok(PromptHookScope {
            cwd: Some(root),
            checkout: Some(checkout),
        })
    }

    fn pinned(
        metadata: &PromptHookMetadata,
        config: HooksConfig,
        scope: PromptHookScope,
        cancellation: PromptHookCancellation,
        shutdown: CancellationToken,
    ) -> Result<Self, &'static str> {
        let invalid = |_| STALE_PROMPT_HOOK_SCOPE;
        // Do not pin a cwd or verify live hook authority when no callback can run.
        let has_hooks = config.enabled && !metadata.hooks.is_empty();
        let cwd = scope
            .cwd
            .filter(|_| has_hooks)
            .map(|path| {
                let canonical = dunce::canonicalize(&path).map_err(invalid)?;
                let dir = open_hook_path(&canonical, true).map_err(invalid)?;
                let identity = HookPathIdentity::new(&dir, true).map_err(invalid)?;
                Ok::<_, &'static str>(PromptHookCwd {
                    requested: path,
                    canonical,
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
        Ok(Self {
            cancellation,
            shutdown,
            config,
            hooks: metadata.hooks.clone(),
            evidence: Arc::new(PromptHookEvidence {
                cwd,
                checkout: scope.checkout,
            }),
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

    /// Waits, cancellably, for the caller's authority instead of failing on contention.
    /// `waiting` runs once when the authority is not immediately available.
    async fn authority<F, Fut, G>(
        &self,
        check_authority: &F,
        waiting: impl FnOnce() + Send,
    ) -> Result<G, PromptHookCheck>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: Future<Output = Result<G, PromptHookCheck>> + Send,
        G: Send,
    {
        tokio::select! {
            biased;
            _ = prompt_hook_cancelled(&self.cancellation, &self.shutdown) => Err(PromptHookCheck::Cancelled),
            authority = async {
                let mut authority = std::pin::pin!(check_authority());
                match futures::poll!(authority.as_mut()) {
                    std::task::Poll::Ready(authority) => authority,
                    std::task::Poll::Pending => {
                        waiting();
                        authority.await
                    }
                }
            } => authority,
        }
    }

    /// The pinned cwd and this chat's checkout, off every lock, then the caller's authority.
    async fn verify<F, Fut, G>(&self, check_authority: &F) -> Result<G, PromptHookCheck>
    where
        F: Fn() -> Fut + Send + Sync,
        Fut: Future<Output = Result<G, PromptHookCheck>> + Send,
        G: Send,
    {
        let evidence = self.evidence.clone();
        let current = tokio::select! {
            biased;
            _ = prompt_hook_cancelled(&self.cancellation, &self.shutdown) => {
                return Err(PromptHookCheck::Cancelled);
            }
            current = tokio::task::spawn_blocking(move || evidence.is_current()) => current,
        };
        if !current.unwrap_or(false) {
            return Err(PromptHookCheck::Stale);
        }
        self.authority(check_authority, || {}).await
    }

    /// This chat's registration, confirmed once per launch: off every lock, before a permit.
    async fn confirm_checkout(&self) -> Result<(), PromptHookCheck> {
        if self.evidence.checkout.is_none() {
            return Ok(());
        }
        let evidence = self.evidence.clone();
        let registered = tokio::task::spawn_blocking(move || {
            evidence
                .checkout
                .as_ref()
                .is_none_or(PromptHookCheckout::is_registered)
        });
        match registered.await {
            Ok(true) => Ok(()),
            _ => Err(PromptHookCheck::Stale),
        }
    }

    /// A fresh handle to the pinned cwd, opened only now so none is held across the waits.
    async fn reopen_cwd(&self) -> Result<Option<(PathBuf, fs::File)>, PromptHookCheck> {
        let evidence = self.evidence.clone();
        let reopened = tokio::task::spawn_blocking(move || {
            evidence
                .cwd
                .as_ref()
                .map(|cwd| cwd.reopen().map(|dir| (cwd.canonical.clone(), dir)))
        });
        match reopened.await {
            Ok(None) => Ok(None),
            Ok(Some(Some(cwd))) => Ok(Some(cwd)),
            _ => Err(PromptHookCheck::Stale),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PromptHookCheck {
    Stale,
    Cancelled,
}

impl PromptHookCheck {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Stale => STALE_PROMPT_HOOK_SCOPE,
            Self::Cancelled => CANCELLED_PROMPT_HOOK,
        }
    }
}

async fn prompt_hook_cancelled(
    cancellation: &PromptHookCancellation,
    shutdown: &CancellationToken,
) {
    tokio::select! {
        _ = cancellation.token.cancelled() => (),
        _ = shutdown.cancelled() => (),
    }
}

impl PromptHookEvidence {
    fn is_current(&self) -> bool {
        self.cwd.as_ref().is_none_or(|cwd| cwd.reopen().is_some())
            && self
                .checkout
                .as_ref()
                .is_none_or(PromptHookCheckout::is_registered)
    }
}

impl PromptHookCwd {
    /// A fresh handle to the pinned cwd, while its path still names the captured directory.
    fn reopen(&self) -> Option<fs::File> {
        if !dunce::canonicalize(&self.requested).is_ok_and(|path| path == self.canonical) {
            return None;
        }
        let dir = open_hook_path(&self.canonical, true).ok()?;
        HookPathIdentity::new(&dir, true)
            .is_ok_and(|identity| identity == self.identity)
            .then_some(dir)
    }
}

impl PromptHookCheckout {
    /// This chat's record in the engine's registry for its source: `Some(false)` when that
    /// registry or source is gone or lacks the record, `None` when it cannot be read or parsed.
    fn registration(&self) -> Option<bool> {
        use crate::files_correction::{registered_worktree_project_mappings, ProjectRegistry};
        #[cfg(test)]
        prompt_hook_launch_fixture::observe(
            prompt_hook_launch_fixture::Observed::RegistryCheck,
            &self.registry,
        );
        match registered_worktree_project_mappings(&self.registry).ok()? {
            ProjectRegistry::Absent => Some(false),
            ProjectRegistry::Mappings(mappings) => Some(
                mappings
                    .iter()
                    .any(|entry| entry.root == self.root && entry.source_root == self.source),
            ),
        }
    }

    /// Only a registry read that lacks this chat's record withdraws it; an unreadable registry
    /// keeps the registration capture confirmed.
    fn is_registered(&self) -> bool {
        self.registration().unwrap_or_else(|| {
            tracing::warn!(
                root = %self.root.display(),
                "prompt hook: worktree registry unreadable, keeping this chat's registration"
            );
            true
        })
    }
}

/// Whether the registry has `root` as a worktree that Refact did not create.
fn is_adopted_checkout(registry: &Path, root: &Path) -> bool {
    use crate::files_correction::{registered_worktree_project_mappings, ProjectRegistry};
    match registered_worktree_project_mappings(registry) {
        Ok(ProjectRegistry::Mappings(mappings)) => {
            mappings.iter().any(|it| it.adopted && it.root == root)
        }
        _ => false,
    }
}

/// A directory's identity, when it opens as one without following a symlink.
fn directory_identity(path: &Path) -> Option<HookPathIdentity> {
    let dir = open_hook_path(path, true).ok()?;
    HookPathIdentity::new(&dir, true).ok()
}

impl PromptHookMetadata {
    fn files_current(&self) -> bool {
        self.files
            .iter()
            .all(|(path, expected)| match read_hook_config_once(path) {
                Ok(HookConfigRead::Absent(_)) => expected.is_none(),
                Ok(HookConfigRead::Stable(stamp, _, _)) => expected.as_ref() == Some(&stamp),
                _ => false,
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
        let (identity, links, _) = Self::with_links(file, directory)?;
        if !directory && links != 1 {
            return Err(io::Error::other("hook config has hard links"));
        }
        Ok(identity)
    }

    /// The identity with the file's link count, so a config replaced while it is open
    /// (no links left) can be told apart from a hard-linked one.
    fn with_links(file: &fs::File, directory: bool) -> io::Result<(Self, u64, fs::Metadata)> {
        let meta = file.metadata()?;
        if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
            return Err(io::Error::other("not a regular hook path"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let identity = Self {
                device: meta.dev(),
                file: meta.ino(),
                change: (!directory).then(|| (meta.ctime(), meta.ctime_nsec())),
            };
            Ok((identity, meta.nlink(), meta))
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let (device, file, links) = windows_hook_file_identity(file)?;
            if meta.file_attributes() & 0x400 != 0 {
                return Err(io::Error::other("hook path is a reparse point"));
            }
            let identity = Self {
                device: device.into(),
                file,
                change: (!directory)
                    .then(|| (meta.last_write_time() as i64, meta.file_size() as i64)),
            };
            Ok((identity, links.into(), meta))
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

/// One version of a config file, as its metadata names it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HookConfigVersion {
    identity: HookPathIdentity,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HookConfigFingerprint {
    version: HookConfigVersion,
    digest: [u8; 32],
}

/// A config descriptor's state at one moment.
struct HookFileState {
    version: HookConfigVersion,
    links: u64,
}

impl HookFileState {
    fn of(file: &fs::File) -> io::Result<Self> {
        let (identity, links, meta) = HookPathIdentity::with_links(file, false)?;
        if links > 1 {
            return Err(io::Error::other("hook config has hard links"));
        }
        Ok(Self {
            version: HookConfigVersion {
                identity,
                len: meta.len(),
                modified: meta.modified().ok(),
            },
            links,
        })
    }

    /// Whether the descriptor still holds the content it held at `self`. A rename over the path
    /// unlinks it, which changes its change time but not its length or modification time.
    fn same_content(&self, after: &Self) -> bool {
        let (before, now) = (&self.version, &after.version);
        before.identity.device == now.identity.device
            && before.identity.file == now.identity.file
            && before.len == now.len
            && before.modified == now.modified
            && (after.links == 0 || before.identity == now.identity)
    }
}

const HOOK_CONFIG_READ_ATTEMPTS: usize = 3;

/// Orders observations of config files, so a commit can tell which of two reads saw a path later.
static HOOK_CONFIG_OBSERVATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn observe_hook_config() -> u64 {
    HOOK_CONFIG_OBSERVATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// One read of a hook config. The `u64`s order the observations that may be committed.
enum HookConfigRead {
    Absent(u64),
    /// The path named this exact version for the whole read.
    Stable(HookConfigFingerprint, Vec<u8>, u64),
    /// A consistent copy of the version the path named when it was opened; a save has since
    /// replaced or removed it.
    Snapshot(HookConfigFingerprint, Vec<u8>),
    /// The file was rewritten in place while it was read, so the bytes are not one version.
    Torn(HookConfigVersion),
    /// The path stopped naming a file between being found and being opened.
    Vanished,
}

/// Symlinked, special, hard-linked or oversized configs are refused rather than retried.
fn read_hook_config_once(path: &Path) -> Result<HookConfigRead, &'static str> {
    let refuse = |_| STALE_PROMPT_HOOK_SCOPE;
    // Ordered before it is seen, so a file created after this absence always orders later.
    let absence = observe_hook_config();
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            #[cfg(test)]
            prompt_hook_launch_fixture::config_phase(
                path,
                prompt_hook_launch_fixture::ConfigPhase::Absent,
            );
            return Ok(HookConfigRead::Absent(absence));
        }
        Err(_) => return Err(STALE_PROMPT_HOOK_SCOPE),
    };
    // Reject special files before opening them, and do not follow any symlink in the config path.
    if !meta.is_file() || meta.len() > MAX_PINNED_HOOK_CONFIG_BYTES {
        return Err(STALE_PROMPT_HOOK_SCOPE);
    }
    match hook_config_path_is_canonical(path) {
        Some(true) => {}
        Some(false) => return Err(STALE_PROMPT_HOOK_SCOPE),
        None => return Ok(HookConfigRead::Vanished),
    }
    #[cfg(test)]
    prompt_hook_launch_fixture::config_phase(
        path,
        prompt_hook_launch_fixture::ConfigPhase::BeforeOpen,
    );
    let file = match open_hook_path(path, false) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HookConfigRead::Vanished),
        Err(_) => return Err(STALE_PROMPT_HOOK_SCOPE),
    };
    #[cfg(test)]
    prompt_hook_launch_fixture::config_phase(path, prompt_hook_launch_fixture::ConfigPhase::Opened);
    let before = HookFileState::of(&file).map_err(refuse)?;
    let bytes = read_hook_config_bytes(&file).map_err(refuse)?;
    #[cfg(test)]
    prompt_hook_launch_fixture::config_phase(path, prompt_hook_launch_fixture::ConfigPhase::Read);
    let after = HookFileState::of(&file).map_err(refuse)?;
    if bytes.len() as u64 != before.version.len || !before.same_content(&after) {
        return Ok(HookConfigRead::Torn(before.version));
    }
    let stamp = HookConfigFingerprint {
        version: before.version,
        digest: Sha256::digest(&bytes).into(),
    };
    // Ordered once the file is open, and stable only if the path still names it afterwards: a
    // read of a newer version is opened, and so ordered, after this check.
    let observed = observe_hook_config();
    #[cfg(test)]
    prompt_hook_launch_fixture::config_phase(
        path,
        prompt_hook_launch_fixture::ConfigPhase::Ordered,
    );
    let current = match open_hook_path(path, false) {
        Ok(current) => {
            let current = HookFileState::of(&current).map_err(refuse)?.version;
            if current.len > MAX_PINNED_HOOK_CONFIG_BYTES {
                return Err(STALE_PROMPT_HOOK_SCOPE);
            }
            Some(current)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(STALE_PROMPT_HOOK_SCOPE),
    };
    if current.is_some() && hook_config_path_is_canonical(path) == Some(false) {
        return Err(STALE_PROMPT_HOOK_SCOPE);
    }
    Ok(if current.as_ref() == Some(&stamp.version) {
        HookConfigRead::Stable(stamp, bytes, observed)
    } else {
        HookConfigRead::Snapshot(stamp, bytes)
    })
}

/// `None` once the path is gone; `Some(false)` when it resolves through a symlink.
fn hook_config_path_is_canonical(path: &Path) -> Option<bool> {
    match dunce::canonicalize(path) {
        Ok(canonical) => Some(std::path::absolute(path).is_ok_and(|path| path == canonical)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(false),
    }
}

/// Reads at most the size limit plus one byte, so an oversized config is refused without being
/// read whole.
fn read_hook_config_bytes(file: &fs::File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_PINNED_HOOK_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PINNED_HOOK_CONFIG_BYTES {
        return Err(io::Error::other("hook config exceeds size limit"));
    }
    Ok(bytes)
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
    view.verify(&check_authority).await?;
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
        record_event_activity(
            &app,
            payload.activity_owner.as_ref(),
            recursion_activity(&event, None, &error),
        );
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
    let results = futures::future::join_all(view.hooks.iter().map(|config| async move {
        let raw = run_prompt_hook(view, config, payload, input, limits, check_authority).await?;
        let cancelled = matches!(raw, RawHookOutcome::Cancelled);
        let outcome = match raw {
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
        };
        Ok::<_, PromptHookCheck>((outcome, cancelled))
    }))
    .await;
    // A completed denial is final: a sibling's launch refusal cannot replace it.
    let completed = view
        .hooks
        .iter()
        .zip(&results)
        .filter_map(|(config, result)| {
            let (outcome, cancelled) = result.as_ref().ok()?;
            Some((config.clone(), outcome.clone(), *cancelled))
        })
        .collect();
    let (configs, outcomes) = rank_prompt_outcomes(completed);
    let mut decision = resolve_control_decision(&outcomes);
    if !matches!(decision.verdict, ControlVerdict::Deny(_)) {
        if let Some(reason) = results.iter().find_map(|result| result.as_ref().err()) {
            return Err(*reason);
        }
        if let Err(reason) = view.verify(check_authority).await {
            decision = ControlDecision {
                verdict: ControlVerdict::Deny(reason.message().into()),
                decided_by: None,
            };
        }
    }
    record_control_activity(
        &app,
        payload.activity_owner.as_ref(),
        &event,
        None,
        &configs,
        &outcomes,
        &view.config.trusted_projects,
        &decision,
    );
    Ok(decision.verdict)
}

/// The completed outcomes in deciding order: a denial that only reflects a cancelled run ranks
/// after every completed one.
fn rank_prompt_outcomes(
    mut completed: Vec<(HookConfig, ControlOutcome, bool)>,
) -> (Vec<HookConfig>, Vec<ControlOutcome>) {
    completed.sort_by_key(|(_, _, cancelled)| *cancelled);
    completed
        .into_iter()
        .map(|(config, outcome, _)| (config, outcome))
        .unzip()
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
        record_event_activity(
            &app,
            payload.activity_owner.as_ref(),
            recursion_activity(&event, payload.tool_name.as_deref(), &error),
        );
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
    record_control_activity(
        &app,
        payload.activity_owner.as_ref(),
        &event,
        tool_name.as_deref(),
        &configs,
        &outcomes,
        &config.trusted_projects,
        &decision,
    );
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
    apply_credited_permission_decision(app, None, session_id, project_dir, request).await
}

/// `apply_permission_decision` for a decision the engine made for its own chat, credited to the
/// owner it captured for that chat.
pub(crate) async fn apply_credited_permission_decision(
    app: AppState,
    owner: Option<HookActivityOwner>,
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
        .with_tool(&request.tool_name, Some(request.tool_input))
        .credited_to(owner);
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
        record_event_activity(
            &app,
            payload.activity_owner.as_ref(),
            recursion_activity(&event, payload.tool_name.as_deref(), &error),
        );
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
    record_observation_activity(
        &app,
        payload.activity_owner.as_ref(),
        &event,
        tool_name.as_deref(),
        &configs,
        &outcomes,
        &config.trusted_projects,
    );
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

/// Reads to EOF, keeping at most `max_bytes` in `buf`; what was read stays there if cancelled.
async fn read_bounded_into<R: AsyncRead + Unpin>(
    reader: Option<R>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) {
    let Some(mut reader) = reader else {
        return;
    };
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let to_store = (max_bytes.saturating_sub(buf.len())).min(n);
                buf.extend_from_slice(&chunk[..to_store]);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod prompt_hook_launch_fixture {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    static PROBE: Mutex<Option<Arc<Probe>>> = Mutex::new(None);

    /// A launch step a test can hold: while armed, `pass` waits until the test resumes it.
    #[derive(Default)]
    pub(super) struct PausePoint {
        armed: AtomicBool,
        entered: Notify,
        release: CancellationToken,
    }

    impl PausePoint {
        pub(super) async fn pass(&self) {
            if self.armed.load(Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.cancelled().await;
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum LaunchPoint {
        /// After the authority wait, before this chat's registration is confirmed.
        Confirmation,
        /// After the cwd is reopened, before the session is taken for spawn.
        FinalStep,
    }

    pub(super) struct Probe {
        chat_id: String,
        pause_for: Option<&'static str>,
        entered: Notify,
        release: CancellationToken,
        pub(super) launcher_entries: AtomicUsize,
        pub(super) stdin_writes: AtomicUsize,
        pub(super) cancelled_and_reaped: AtomicUsize,
        pub(super) permits: AtomicUsize,
        pub(super) authority_waiting: Notify,
        pub(super) prepared: AtomicUsize,
        pub(super) completed: Notify,
        pub(super) confirmation: PausePoint,
        pub(super) final_step: PausePoint,
    }

    impl Probe {
        pub(super) async fn before_launch(&self, command: &str) {
            if self.pause_for.is_none_or(|needle| command.contains(needle)) {
                self.entered.notify_one();
                self.release.cancelled().await;
            }
        }

        fn point(&self, point: LaunchPoint) -> &PausePoint {
            match point {
                LaunchPoint::Confirmation => &self.confirmation,
                LaunchPoint::FinalStep => &self.final_step,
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
                permits: AtomicUsize::new(0),
                authority_waiting: Notify::new(),
                prepared: AtomicUsize::new(0),
                completed: Notify::new(),
                confirmation: PausePoint::default(),
                final_step: PausePoint::default(),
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

        pub(crate) fn permits(&self) -> usize {
            self.0.permits.load(Ordering::Relaxed)
        }

        /// Resolves once a launch found the Send's authority busy and started waiting for it.
        pub(crate) async fn authority_waiting(&self) {
            self.0.authority_waiting.notified().await;
        }

        /// How many times a launch reopened its cwd and finished its pre-spawn checks.
        pub(crate) fn prepared(&self) -> usize {
            self.0.prepared.load(Ordering::Relaxed)
        }

        /// Resolves once a hook process ran to completion.
        pub(crate) async fn completed(&self) {
            self.0.completed.notified().await;
        }

        pub(crate) fn arm(&self, point: LaunchPoint) {
            self.0.point(point).armed.store(true, Ordering::SeqCst);
        }

        pub(crate) async fn reached(&self, point: LaunchPoint) {
            self.0.point(point).entered.notified().await;
        }

        pub(crate) fn resume(&self, point: LaunchPoint) {
            self.0.point(point).release.cancel();
        }
    }

    impl Drop for Barrier {
        fn drop(&mut self) {
            PROBE.lock().unwrap().take();
            self.release();
            self.resume(LaunchPoint::Confirmation);
            self.resume(LaunchPoint::FinalStep);
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Observed {
        /// A check of this chat's checkout registration, keyed by its project's registry dir.
        RegistryCheck,
        /// Capture finished reading a project's hook configs, keyed by the project dir.
        ConfigsRead,
    }

    type Observer = Arc<dyn Fn() + Send + Sync>;

    static OBSERVERS: Mutex<Vec<(Observed, PathBuf, Observer)>> = Mutex::new(Vec::new());

    pub(super) fn observe(kind: Observed, path: &Path) {
        let observers: Vec<_> = OBSERVERS
            .lock()
            .unwrap()
            .iter()
            .filter(|(observed, key, _)| *observed == kind && key == path)
            .map(|(_, _, observer)| observer.clone())
            .collect();
        for observer in observers {
            observer();
        }
    }

    pub(crate) struct ObserverGuard(Observed, PathBuf);

    impl ObserverGuard {
        pub(crate) fn install(
            kind: Observed,
            path: &Path,
            observer: impl Fn() + Send + Sync + 'static,
        ) -> Self {
            let observer: Observer = Arc::new(observer);
            OBSERVERS
                .lock()
                .unwrap()
                .push((kind, path.to_path_buf(), observer));
            Self(kind, path.to_path_buf())
        }
    }

    impl Drop for ObserverGuard {
        fn drop(&mut self) {
            OBSERVERS
                .lock()
                .unwrap()
                .retain(|(kind, path, _)| (*kind, path) != (self.0, &self.1));
        }
    }

    /// Where a hook config read is, for tests that change the file underneath it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ConfigPhase {
        /// The config path was found missing.
        Absent,
        /// The config path was found and is about to be opened.
        BeforeOpen,
        /// The config was opened; nothing of it has been checked or read yet.
        Opened,
        /// Its bytes were read; the descriptor and path have not been rechecked yet.
        Read,
        /// The read is consistent and took its order; the path has not been rechecked yet.
        Ordered,
        /// The read settled; its hooks are about to be committed for the path.
        Commit,
    }

    type ConfigObserver = Arc<dyn Fn(ConfigPhase) + Send + Sync>;

    static CONFIG_OBSERVERS: Mutex<Vec<(PathBuf, ConfigObserver)>> = Mutex::new(Vec::new());

    pub(super) fn config_phase(path: &Path, phase: ConfigPhase) {
        let observers: Vec<_> = CONFIG_OBSERVERS
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key == path)
            .map(|(_, observer)| observer.clone())
            .collect();
        for observer in observers {
            observer(phase);
        }
    }

    pub(crate) struct ConfigObserverGuard(PathBuf);

    impl ConfigObserverGuard {
        pub(crate) fn install(
            path: &Path,
            observer: impl Fn(ConfigPhase) + Send + Sync + 'static,
        ) -> Self {
            let observer: ConfigObserver = Arc::new(observer);
            CONFIG_OBSERVERS
                .lock()
                .unwrap()
                .push((path.to_path_buf(), observer));
            Self(path.to_path_buf())
        }
    }

    impl Drop for ConfigObserverGuard {
        fn drop(&mut self) {
            CONFIG_OBSERVERS
                .lock()
                .unwrap()
                .retain(|(path, _)| *path != self.0);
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
    let semaphore =
        HOOK_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_HOOKS));
    let waiting = || {
        #[cfg(test)]
        if let Some(probe) = probe.as_ref() {
            probe.authority_waiting.notify_one();
        }
    };
    // The Send's authority comes first, then this chat's registration and a shared permit,
    // then the reopened cwd. The session is held only from the final take through spawn.
    let launch = async {
        #[cfg(test)]
        if let Some(probe) = probe.as_ref() {
            probe.before_launch(&config.command).await;
        }
        drop(view.authority(check_authority, &waiting).await?);
        #[cfg(test)]
        if let Some(probe) = probe.as_ref() {
            probe.confirmation.pass().await;
        }
        view.confirm_checkout().await?;
        let permit = semaphore.acquire().await;
        let permit = permit.expect("hook semaphore should not be closed");
        #[cfg(test)]
        if let Some(probe) = probe.as_ref() {
            probe.permits.fetch_add(1, Ordering::Relaxed);
        }
        let cwd = view.reopen_cwd().await?;
        #[cfg(test)]
        if let Some(probe) = probe.as_ref() {
            probe.prepared.fetch_add(1, Ordering::Relaxed);
            probe.final_step.pass().await;
        }
        // Take the session at once when it is free; otherwise wait for it, fairly, keeping the
        // permit: session holds are short and do no I/O.
        let authority = match futures::FutureExt::now_or_never(check_authority()) {
            Some(authority) => authority?,
            None => view.authority(check_authority, &waiting).await?,
        };
        Ok::<_, PromptHookCheck>((permit, cwd, authority))
    };
    let (_permit, cwd, authority) = tokio::select! {
        biased;
        _ = prompt_hook_cancelled(&view.cancellation, &view.shutdown) => {
            return Ok(RawHookOutcome::Cancelled);
        }
        launch = launch => launch?,
    };
    let mut child = {
        let _gate = view
            .cancellation
            .launch_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if view.is_cancelled() {
            return Ok(RawHookOutcome::Cancelled);
        }
        let mut cmd = make_hook_command(config, payload);
        configure_prompt_command(&mut cmd, cwd.as_ref());
        match PromptHookChild::spawn(cmd) {
            Ok(child) => child,
            Err(error) => {
                return Ok(RawHookOutcome::Failed(format!(
                    "failed to spawn prompt hook: {error}"
                )))
            }
        }
    };
    drop((authority, cwd));
    // The hook timeout covers only the hook process, never the waits before its launch.
    let timeout = Duration::from_secs(config.timeout.unwrap_or(limits.default_timeout_secs));
    let deadline = tokio::time::Instant::now() + timeout;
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
            return Ok(failed_cleanup(result, error));
        }
        #[cfg(test)]
        if matches!(result, RawHookOutcome::Cancelled) {
            if let Some(probe) = prompt_hook_launch_fixture::for_chat(&payload.session_id) {
                probe.cancelled_and_reaped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    #[cfg(test)]
    if matches!(result, RawHookOutcome::Completed { .. }) {
        if let Some(probe) = prompt_hook_launch_fixture::for_chat(&payload.session_id) {
            probe.completed.notify_one();
        }
    }
    Ok(result)
}

/// A run whose cleanup failed keeps its cancellation, so its denial still ranks as cancelled.
fn failed_cleanup(result: RawHookOutcome, error: io::Error) -> RawHookOutcome {
    if result == RawHookOutcome::Cancelled {
        tracing::warn!("prompt hook cleanup after cancellation failed: {error}");
        return RawHookOutcome::Cancelled;
    }
    RawHookOutcome::Failed(format!("prompt hook cleanup failed: {error}"))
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

fn configure_prompt_command(cmd: &mut tokio::process::Command, cwd: Option<&(PathBuf, fs::File)>) {
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let dir = cwd.map(|(_, dir)| dir.as_raw_fd());
        // SAFETY: setsid and fchdir are async-signal-safe; the launch owns the directory fd
        // through spawn.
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
    if let Some((canonical, _)) = cwd {
        cmd.current_dir(canonical);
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
    fn spawn(cmd: tokio::process::Command) -> io::Result<Self> {
        Self::spawn_grouped(cmd, true)
    }

    /// `grouped`: the command leads its own process group, which is killed along with it.
    fn spawn_grouped(mut cmd: tokio::process::Command, grouped: bool) -> io::Result<Self> {
        #[cfg(unix)]
        let exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        let child = cmd.spawn()?;
        #[cfg(unix)]
        let group = grouped.then(|| child.id().expect("just spawned") as libc::pid_t);
        #[cfg(not(unix))]
        let _ = grouped;
        Ok(Self {
            child,
            #[cfg(unix)]
            group,
            #[cfg(unix)]
            exits,
        })
    }

    /// Resolves once the group leader has exited, without reaping it.
    #[cfg(unix)]
    async fn group_leader_exited(&mut self, pid: libc::pid_t) -> io::Result<()> {
        loop {
            match prompt_hook_exit_ready(pid) {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    if self.exits.recv().await.is_none() {
                        return Err(io::Error::other("prompt hook exit signal closed"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        #[cfg(unix)]
        if let Some(pid) = self.group {
            self.group_leader_exited(pid).await?;
            self.kill_group()?;
        }
        self.child.wait().await
    }

    /// Resolves once the leader has exited. A group leader stays unreaped: its PID is the
    /// group's ID, so the group can still be killed safely afterwards.
    async fn leader_exited(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(pid) = self.group {
            return self.group_leader_exited(pid).await;
        }
        self.child.wait().await.map(drop)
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
                let errno = error.raw_os_error();
                // macOS answers EPERM for a group left with only its exited leader; that counts
                // as gone only if a listing after the refusal shows no live member.
                if errno != Some(libc::ESRCH)
                    && !refact_exec::process_group::eperm_left_no_live_member(errno, || {
                        refact_exec::process_group::list_members(pid)
                    })
                {
                    return Err(error);
                }
            }
            self.group = None;
        }
        Ok(())
    }

    /// Reaps only the leader; a reaped PID can be reused, so its group is never signalled again.
    async fn wait_leader(&mut self) -> io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await;
        #[cfg(unix)]
        if status.is_ok() {
            self.group = None;
        }
        status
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

/// Whether the engine is the foreground process group of its controlling terminal (CLI use).
/// Opening /dev/tty never blocks (`O_NONBLOCK`) nor acquires a terminal (`O_NOCTTY`); `ENXIO`
/// (no controlling terminal) and any other error count as no terminal.
#[cfg(unix)]
fn engine_owns_terminal_foreground() -> bool {
    #[cfg(test)]
    if let Ok(foreground) = HOOK_TERMINAL_FOREGROUND.try_with(|foreground| *foreground) {
        return foreground;
    }
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open("/dev/tty")
        .is_ok_and(|tty| unsafe { libc::tcgetpgrp(tty.as_raw_fd()) == libc::getpgrp() })
}

#[cfg(all(test, unix))]
tokio::task_local! {
    /// Stands in for the terminal probe, so a test chooses how its hooks are spawned.
    static HOOK_TERMINAL_FOREGROUND: bool;
}

#[cfg(test)]
tokio::task_local! {
    /// Woken when a hook's leader has exited while its output is still open.
    static HOOK_DRAIN_ENTERED: Arc<tokio::sync::Notify>;
    /// When set, that drain waits for it before looking at its output, shutdown or deadline.
    static HOOK_DRAIN_RESUME: Arc<tokio::sync::Notify>;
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
    cmd.kill_on_drop(true);
    // In the foreground of a terminal (CLI use) the hook stays in the engine's group as it always
    // did: job control reaches it and only its own process is killed. Elsewhere it leads its own
    // group, killed as a whole on drop, timeout or shutdown. Unlike prompt hooks it never starts a
    // session: without a pre_exec hook std spawns it via posix_spawn instead of forking the engine.
    #[cfg(unix)]
    let grouped = !engine_owns_terminal_foreground();
    #[cfg(not(unix))]
    let grouped = false;
    #[cfg(unix)]
    if grouped {
        cmd.process_group(0);
    }
    let mut child = match PromptHookChild::spawn_grouped(cmd, grouped) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("hooks_runner: failed to spawn '{}': {}", config.command, e);
            return RawHookOutcome::Failed(format!("failed to spawn: {}", e));
        }
    };

    let stdin = child.child.stdin.take();
    let stdout = child.child.stdout.take();
    let stderr = child.child.stderr.take();
    let max_output = limits.max_output_bytes;
    let (mut stdout_bytes, mut stderr_bytes) = (Vec::new(), Vec::new());
    let cancelled = async {
        match shutdown {
            Some(shutdown) => shutdown.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancelled);
    let leader = {
        // Writing the payload, reading the output and waiting for the leader all share the
        // hook's deadline and shutdown: a hook that never reads its stdin cannot hold us.
        let write = async move {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(payload_json.as_bytes()).await;
            }
        };
        let read = async {
            tokio::join!(
                read_bounded_into(stdout, &mut stdout_bytes, max_output),
                read_bounded_into(stderr, &mut stderr_bytes, max_output),
            )
        };
        tokio::pin!(write, read);
        let (mut written, mut drained) = (false, false);
        let exited = loop {
            tokio::select! {
                biased;
                _ = &mut cancelled => {
                    tracing::info!("hooks_runner: shutdown requested, killing hook: {}", config.command);
                    let _ = child.kill_and_reap().await;
                    return RawHookOutcome::Cancelled;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    tracing::warn!("hooks_runner: hook timed out after {}s, killing process: {}", timeout_secs, config.command);
                    let _ = child.kill_and_reap().await;
                    return RawHookOutcome::Timeout;
                }
                _ = &mut write, if !written => written = true,
                _ = &mut read, if !drained => drained = true,
                exited = child.leader_exited() => break exited,
            }
        };
        if let Err(e) = exited {
            tracing::warn!(
                "hooks_runner: failed to wait for '{}': {}",
                config.command,
                e
            );
            let _ = child.kill_and_reap().await;
            return RawHookOutcome::Failed(format!("failed to wait: {}", e));
        }
        // A background child that inherited stdout or stderr can hold them open after the
        // leader exits: they are read only until the same deadline or shutdown, and no result
        // is ever taken from output that was cut off.
        #[cfg(test)]
        if !drained {
            if let Ok(entered) = HOOK_DRAIN_ENTERED.try_with(Arc::clone) {
                entered.notify_one();
            }
            if let Ok(resume) = HOOK_DRAIN_RESUME.try_with(Arc::clone) {
                resume.notified().await;
            }
        }
        let cut_off = loop {
            if drained {
                break None;
            }
            tokio::select! {
                biased;
                // As before the exit, shutdown and the deadline beat output that ends with them.
                _ = &mut cancelled => break Some(RawHookOutcome::Cancelled),
                _ = tokio::time::sleep_until(deadline) => break Some(RawHookOutcome::Timeout),
                _ = &mut read => drained = true,
                _ = &mut write, if !written => written = true,
            }
        };
        if let Some(outcome) = cut_off {
            let until = match outcome {
                RawHookOutcome::Cancelled => "shutdown".to_string(),
                _ => format!("its {timeout_secs}s timeout"),
            };
            tracing::warn!(
                "hooks_runner: '{}' exited but its output stayed open until {until}; its result is discarded",
                config.command
            );
            #[cfg(unix)]
            let _ = child.kill_group();
            let _ = child.wait_leader().await;
            return outcome;
        }
        child.wait_leader().await
    };
    match leader {
        Ok(status) => RawHookOutcome::Completed {
            code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        },
        Err(e) => {
            tracing::warn!(
                "hooks_runner: failed to wait for '{}': {}",
                config.command,
                e
            );
            RawHookOutcome::Failed(format!("failed to wait: {}", e))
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
            let content = read_hook_config_bytes(file);
            if size == limit {
                assert_eq!(content.unwrap(), fixture);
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
        let config = app.gcx.hooks_config.clone();
        let metadata = current_prompt_hook_metadata(
            None,
            project.as_deref(),
            &config,
            &app.paths.config_dir,
            None,
        )?;
        let scope = PromptHookScope {
            cwd: project,
            checkout: None,
        };
        let shutdown = app.gcx.shutdown.clone();
        PromptHookView::pinned(&metadata, config, scope, cancellation, shutdown)
    }

    fn worktree_checkout_paths(cache_dir: &Path, source: &Path) -> (PathBuf, PathBuf) {
        let hash = refact_worktrees::service::project_hash_for_path(source);
        let root = cache_dir
            .join("worktrees")
            .join(hash)
            .join("prompt-hook-test");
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
        let config = HooksConfig {
            enabled: true,
            ..HooksConfig::default()
        };
        let absent = cache.get_or_load(None, &config, &path, None).unwrap();
        assert!(absent.hooks.is_empty());
        assert_eq!(absent.files.len(), 1);
        assert!(absent.files[0].1.is_none());
        write_prompt_config(&path, &["echo new"]);
        assert!(Arc::ptr_eq(
            &absent,
            &cache.get_or_load(None, &config, &path, None).unwrap()
        ));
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
        // A captured view keeps its committed hook set; the next capture reads every change.
        let cache = PromptHookMetadataCache::default();
        let cached = || {
            let hooks = &app.gcx.hooks_config;
            current_prompt_hook_metadata(Some(&cache), Some(root.as_path()), hooks, &config, None)
        };
        let mut content = b"hooks: {}\n#".to_vec();
        content.resize(MAX_PINNED_HOOK_CONFIG_BYTES as usize, b'x');
        fs::write(&path, &content).unwrap();
        let view = capture().unwrap();
        assert!(cached().unwrap().hooks.is_empty());
        content.push(b'x');
        fs::write(&path, &content).unwrap();
        assert!(view.evidence.is_current());
        assert!(capture().is_err());
        assert!(cached().is_err());
        fs::remove_file(&path).unwrap();
        let view = capture().unwrap();
        assert!(cached().unwrap().hooks.is_empty());
        write_prompt_config(&config, &["echo new"]);
        assert!(view.evidence.is_current());
        assert_eq!(cached().unwrap().hooks[0].command, "echo new");
        let view = capture().unwrap();
        write_prompt_config(&config, &["echo old"]); // same length, different exact bytes
        assert!(view.evidence.is_current());
        assert_eq!(view.hooks[0].command, "echo new");
        assert_eq!(cached().unwrap().hooks[0].command, "echo old");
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
        write_worktree_registration(&app.paths.cache_dir, &source, b"{malformed registry");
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
        assert!(view.evidence.checkout.is_some());
        assert!(view.evidence.is_current());
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_capture_accepts_only_adopted_checkouts_outside_the_cache() {
        clear_hook_cache_for_tests();
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let editor = tempfile::tempdir().unwrap();
        let source = dunce::canonicalize(workspace.path()).unwrap();
        let config = dunce::canonicalize(config.path()).unwrap();
        let root = dunce::canonicalize(editor.path()).unwrap();
        let app = test_app(&config, &source, true).await;
        write_prompt_config(&config, &["echo prompt"]);
        let registry = |id: String| {
            let record = serde_json::json!({
                "meta": {
                    "id": id, "kind": "adopted", "root": root, "enforce": true,
                    "source_workspace_root": source, "repo_root": source,
                },
                "created_at": "test", "updated_at": "test",
            });
            let hash = refact_worktrees::service::project_hash_for_path(&source);
            let registry = serde_json::json!({
                "schema_version": 1, "source_workspace_root": source, "project_hash": hash,
                "records": [], "adopted": [record],
            });
            registry.to_string()
        };
        let id = refact_worktrees::service::adopted_worktree_id(&root);
        for (id, accepted) in [(id, true), ("adopted-another".into(), false)] {
            let registry = registry(id);
            write_worktree_registration(&app.paths.cache_dir, &source, registry.as_bytes());
            let checkout = Some((root.clone(), source.clone()));
            let project = Some(source.clone());
            let cancellation = PromptHookCancellation::default();
            let view = PromptHookView::capture(&app, project, checkout, cancellation).await;
            match view {
                Ok(view) => {
                    assert!(accepted && view.evidence.is_current());
                    assert_eq!(view.project_dir(), root.to_str().unwrap());
                }
                Err(error) => {
                    assert!(!accepted, "{error:?}");
                    assert_eq!(error, PromptHookCaptureError::UnresolvedRegistration);
                }
            }
        }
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
        // The captured scope still runs once its project is no longer a workspace folder.
        let view = capture();
        let roots = &app.workspace.documents_state.workspace_folders;
        *roots.lock().unwrap() = vec![root.join("unrelated")];
        assert_eq!(
            run_pinned_prompt_hooks(app.clone(), view, payload, std::future::ready(()), || {
                std::future::ready(Some(()))
            })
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
            // A busy session makes the preliminary check wait rather than fail the Send.
            let session = tokio::sync::Mutex::new(());
            let busy = session.lock().await;
            let waiting = tokio::sync::Notify::new();
            let run = super::run_pinned_prompt_hooks(
                app.clone(),
                view,
                HookPayload::new(
                    &HookEvent::UserPromptSubmit,
                    "busy-early".into(),
                    String::new(),
                )
                .with_user_prompt("exact submitted prompt".into()),
                async { started.store(true, Ordering::Relaxed) },
                || async {
                    if started.load(Ordering::Relaxed) {
                        return launch_authority;
                    }
                    preliminary_checks.fetch_add(1, Ordering::Relaxed);
                    waiting.notify_one();
                    drop(session.lock().await);
                    Ok(())
                },
            );
            tokio::pin!(run);
            tokio::select! {
                _ = &mut run => panic!("the preliminary check must wait for the busy session"),
                _ = waiting.notified() => {}
            }
            drop(busy);
            let verdict = run.await;
            assert_eq!(verdict, launch_authority.map(|()| ControlVerdict::Allow));
            assert_eq!(preliminary_checks.load(Ordering::Relaxed), 1);
            if launch_authority.is_ok() {
                let received: serde_json::Value =
                    serde_json::from_slice(&fs::read(&received_path).unwrap()).unwrap();
                assert_eq!(received["user_prompt"], "exact submitted prompt");
            } else {
                assert!(
                    !received_path.exists(),
                    "stale authority must prevent launch"
                );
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
                // A busy final check waits for the session; a completed denial never rechecks.
                let session = tokio::sync::Mutex::new(());
                let mut held = Some(session.lock().await);
                let waiting = tokio::sync::Notify::new();
                let run = super::run_pinned_prompt_hooks(
                    app.clone(),
                    view,
                    HookPayload::new(
                        &HookEvent::UserPromptSubmit,
                        "postflight".into(),
                        String::new(),
                    ),
                    std::future::ready(()),
                    || async {
                        // Checks: the preliminary one, two per launch, then the final one.
                        if checks.fetch_add(1, Ordering::Relaxed) >= 3 && busy {
                            waiting.notify_one();
                            drop(session.lock().await);
                        }
                        Ok(())
                    },
                );
                tokio::pin!(run);
                let finished = tokio::select! {
                    verdict = &mut run => Some(verdict),
                    _ = waiting.notified() => None,
                };
                assert_eq!(finished.is_none(), busy && !denies, "{command}");
                held.take();
                let verdict = match finished {
                    Some(verdict) => verdict,
                    None => run.await,
                };
                assert_eq!(verdict, Ok(expected.clone()), "{command}");
                assert_eq!(checks.load(Ordering::Relaxed), if denies { 3 } else { 4 });
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_keeps_its_captured_config_across_identical_saves() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let config = root.join("config");
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        let app = test_app(&config, &workspace, true).await;
        let path = config.join("hooks.yaml");
        let resave = format!("cp '{0}' '{0}.tmp' && mv '{0}.tmp' '{0}'", path.display());
        let denied = format!("{resave}; echo 'denied by fixture' >&2; exit 2");
        for (command, resave_before_launch, expected) in [
            (resave.as_str(), false, ControlVerdict::Allow),
            ("exit 0", true, ControlVerdict::Allow),
            (
                denied.as_str(),
                false,
                ControlVerdict::Deny("denied by fixture".into()),
            ),
        ] {
            write_prompt_config(&config, &[command]);
            let saved = fs::read(&path).unwrap();
            let inode = fs::metadata(&path).unwrap().ino();
            let view = isolated_prompt_view(
                &app,
                Some(workspace.clone()),
                PromptHookCancellation::default(),
            )
            .unwrap();
            if resave_before_launch {
                fs::write(config.join("hooks.yaml.tmp"), &saved).unwrap();
                fs::rename(config.join("hooks.yaml.tmp"), &path).unwrap();
            }
            let verdict = run_pinned_prompt_hooks(
                app.clone(),
                view,
                HookPayload::new(
                    &HookEvent::UserPromptSubmit,
                    "resaved".into(),
                    String::new(),
                ),
                std::future::ready(()),
                || std::future::ready(Some(())),
            )
            .await;
            assert_eq!(fs::read(&path).unwrap(), saved, "{command}");
            assert_ne!(fs::metadata(&path).unwrap().ino(), inode, "{command}");
            assert_eq!(verdict, expected, "{command}");
        }
    }

    #[cfg(unix)]
    async fn publish_worktree_registration(cache_dir: &Path, source: &Path, id: &str) -> PathBuf {
        let service = crate::worktrees::service::WorktreeService::new_async(
            cache_dir.to_path_buf(),
            source.to_path_buf(),
        )
        .await
        .unwrap();
        let old = service.load_registry().await.unwrap();
        let mut registry = old.clone();
        let root = service.worktree_path_for_id(id).unwrap();
        fs::create_dir_all(&root).unwrap();
        registry
            .records
            .push(crate::worktrees::types::WorktreeRegistryRecord {
                creator_chat_id: None,
                meta: crate::worktrees::types::WorktreeMeta {
                    id: id.into(),
                    kind: "chat".into(),
                    root: root.clone(),
                    source_workspace_root: source.to_path_buf(),
                    repo_root: source.to_path_buf(),
                    branch: None,
                    base_branch: None,
                    base_commit: None,
                    task_id: None,
                    card_id: None,
                    agent_id: None,
                    enforce: false,
                },
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                last_seen_at: None,
                references: vec![],
                last_known_status: None,
            });
        service
            .compare_and_save_registry(&old, &registry)
            .await
            .unwrap();
        root
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_ignores_unrelated_registry_publications() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, source) = (base.join("config"), base.join("source"));
        let unrelated = base.join("unrelated");
        for dir in [&config, &source, &unrelated] {
            fs::create_dir(dir).unwrap();
        }
        let app = test_app(&config, &source, true).await;
        let cache_dir = app.paths.cache_dir.clone();
        let root = publish_worktree_registration(&cache_dir, &source, "attached").await;
        let payload = HookPayload::new(
            &HookEvent::UserPromptSubmit,
            "attached".into(),
            String::new(),
        );
        for (index, mid_hook) in [true, false].into_iter().enumerate() {
            let command = if mid_hook {
                "echo started > started; while [ ! -e go ]; do sleep 0.01; done"
            } else {
                "exit 0"
            };
            write_prompt_config(&config, &[command]);
            let view = PromptHookView::capture(
                &app,
                Some(source.clone()),
                Some((root.clone(), source.clone())),
                PromptHookCancellation::default(),
            )
            .await
            .unwrap();
            assert!(view.has_hooks());
            let unrelated_id = format!("unrelated-{index}");
            if !mid_hook {
                publish_worktree_registration(&cache_dir, &unrelated, &unrelated_id).await;
            }
            let run = tokio::spawn(run_pinned_prompt_hooks(
                app.clone(),
                view,
                payload.clone(),
                std::future::ready(()),
                || std::future::ready(Some(())),
            ));
            if mid_hook {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !root.join("started").exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("prompt hook did not start");
                publish_worktree_registration(&cache_dir, &unrelated, &unrelated_id).await;
                fs::write(root.join("go"), b"").unwrap();
            }
            let verdict = tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(verdict, ControlVerdict::Allow, "mid_hook={mid_hook}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_capture_keeps_the_pinned_project_scope() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        let removed = base.join("removed");
        for dir in [&config, &workspace, &removed] {
            fs::create_dir(dir).unwrap();
        }
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.join("cache"),
            config.clone(),
        )
        .await;
        let hooks = &mut Arc::get_mut(&mut gcx).unwrap().hooks_config;
        hooks.enabled = true;
        hooks.trusted_projects = [&removed, &workspace]
            .map(|path| path.to_string_lossy().into_owned())
            .to_vec();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
        let app = AppState::from_gcx(gcx).await;
        let (missing, _) = worktree_checkout_paths(&app.paths.cache_dir, &workspace);
        let checkout = Some((missing, workspace.clone()));
        let capture = |project: &PathBuf, checkout: Option<(PathBuf, PathBuf)>| {
            PromptHookView::capture(
                &app,
                Some(project.clone()),
                checkout,
                PromptHookCancellation::default(),
            )
        };

        let claude = base.join("claude");
        app.gcx
            .prompt_hook_metadata
            .set_global_claude(Some(claude.clone()));
        let run = |view| {
            let payload =
                HookPayload::new(&HookEvent::UserPromptSubmit, "pinned".into(), String::new());
            let check = || std::future::ready(Some(()));
            run_pinned_prompt_hooks(app.clone(), view, payload, std::future::ready(()), check)
        };

        // Without an applicable hook, project and worktree scope never block a Send.
        assert!(!capture(&removed, None).await.unwrap().has_hooks());
        assert!(!capture(&workspace, checkout.clone())
            .await
            .unwrap()
            .has_hooks());

        // The chat's pinned project keeps its trusted hooks after leaving the workspace.
        #[cfg(unix)]
        let denial = "echo 'denied by the pinned project' >&2; exit 2";
        #[cfg(windows)]
        let denial = "1>&2 echo denied by the pinned project & exit /b 2";
        write_prompt_config(&removed.join(".refact"), &[denial]);
        let view = capture(&removed, None).await.unwrap();
        assert_eq!(view.project_dir(), removed.to_str().unwrap());
        assert_eq!(
            run(view).await,
            ControlVerdict::Deny("denied by the pinned project".into())
        );
        fs::remove_file(removed.join(".refact").join("hooks.yaml")).unwrap();
        write_prompt_config(&workspace.join(".refact"), &["exit 0"]);
        let view = capture(&workspace, None).await.unwrap();
        assert_eq!(view.hooks.len(), 1);
        assert_eq!(view.project_dir(), workspace.to_str().unwrap());
        fs::remove_file(workspace.join(".refact").join("hooks.yaml")).unwrap();

        // Injected global Claude settings govern it too, run from the same pinned project.
        fs::create_dir(&claude).unwrap();
        let hook = serde_json::json!({"type": "command", "command": "exit 0"});
        let settings = serde_json::json!({"hooks": {"UserPromptSubmit": [{"hooks": [hook]}]}});
        fs::write(claude.join("settings.json"), settings.to_string()).unwrap();
        let view = capture(&removed, None).await.unwrap();
        assert_eq!(view.hooks.len(), 1);
        assert!(matches!(view.hooks[0].source, CommandSource::GlobalClaude));
        assert_eq!(view.project_dir(), removed.to_str().unwrap());
        assert_eq!(run(view).await, ControlVerdict::Allow);
        assert_eq!(
            capture(&workspace, checkout).await.err(),
            Some(PromptHookCaptureError::MissingCheckout)
        );
    }

    #[cfg(unix)]
    async fn withdraw_worktree_registration(cache_dir: &Path, source: &Path, id: &str) {
        let service = crate::worktrees::service::WorktreeService::new_async(
            cache_dir.to_path_buf(),
            source.to_path_buf(),
        )
        .await
        .unwrap();
        let old = service.load_registry().await.unwrap();
        let mut registry = old.clone();
        registry.records.retain(|record| record.meta.id != id);
        service
            .compare_and_save_registry(&old, &registry)
            .await
            .unwrap();
    }

    #[cfg(unix)]
    async fn attached_worktree_app(base: &Path, command: &str) -> (AppState, PathBuf, PathBuf) {
        let (config, source) = (base.join("config"), base.join("source"));
        fs::create_dir(&source).unwrap();
        write_prompt_config(&config, &[command]);
        let app = test_app(&config, &source, true).await;
        let root = publish_worktree_registration(&app.paths.cache_dir, &source, "attached").await;
        (app, source, root)
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_reads_the_registry_outside_its_authority() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (app, source, root) = attached_worktree_app(&base, "exit 0").await;
        let registry = root.parent().unwrap().to_path_buf();
        let view = PromptHookView::capture(
            &app,
            Some(source.clone()),
            Some((root, source)),
            PromptHookCancellation::default(),
        )
        .await
        .unwrap();
        // Stands in for the session lock and owner guard of a real Send.
        struct Authority(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Authority {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reads = Arc::new([(); 2].map(|_| std::sync::atomic::AtomicUsize::new(0)));
        let _observer = prompt_hook_launch_fixture::ObserverGuard::install(
            prompt_hook_launch_fixture::Observed::RegistryCheck,
            &registry,
            {
                let (held, reads) = (held.clone(), reads.clone());
                move || {
                    reads[0].fetch_add(1, Ordering::SeqCst);
                    if held.load(Ordering::SeqCst) {
                        reads[1].fetch_add(1, Ordering::SeqCst);
                    }
                }
            },
        );
        let verdict = super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(
                &HookEvent::UserPromptSubmit,
                "registry".into(),
                String::new(),
            ),
            std::future::ready(()),
            || {
                held.store(true, Ordering::SeqCst);
                std::future::ready(Ok::<_, PromptHookCheck>(Authority(held.clone())))
            },
        )
        .await;
        assert_eq!(verdict, Ok(ControlVerdict::Allow));
        assert!(reads[0].load(Ordering::SeqCst) > 0);
        assert_eq!(
            reads[1].load(Ordering::SeqCst),
            0,
            "registry read under the Send's authority"
        );
    }

    #[cfg(unix)]
    async fn attached_worktree_view(app: &AppState, source: &Path, root: &Path) -> PromptHookView {
        PromptHookView::capture(
            app,
            Some(source.to_path_buf()),
            Some((root.to_path_buf(), source.to_path_buf())),
            PromptHookCancellation::default(),
        )
        .await
        .unwrap()
    }

    /// Runs a worktree chat's hook up to `point`, does `change`, then lets the launch finish.
    #[cfg(unix)]
    async fn launch_after_registry_change<C: Future<Output = ()>>(
        app: &AppState,
        view: PromptHookView,
        chat: &'static str,
        point: prompt_hook_launch_fixture::LaunchPoint,
        change: impl FnOnce() -> C,
    ) -> (
        Result<ControlVerdict, PromptHookCheck>,
        prompt_hook_launch_fixture::Barrier,
    ) {
        let barrier =
            prompt_hook_launch_fixture::Barrier::install_matching(chat, Some("never-paused"));
        barrier.arm(point);
        let run = tokio::spawn(super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(&HookEvent::UserPromptSubmit, chat.into(), String::new()),
            std::future::ready(()),
            || std::future::ready(Ok::<_, PromptHookCheck>(())),
        ));
        tokio::time::timeout(Duration::from_secs(5), barrier.reached(point))
            .await
            .unwrap();
        change().await;
        barrier.resume(point);
        let verdict = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("the launch did not finish")
            .unwrap();
        (verdict, barrier)
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_refuses_a_checkout_withdrawn_before_its_confirmation() {
        use prompt_hook_launch_fixture::LaunchPoint;
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (app, source, root) = attached_worktree_app(&base, "touch ran").await;
        let view = attached_worktree_view(&app, &source, &root).await;
        let cache_dir = app.paths.cache_dir.clone();
        let withdraw = || withdraw_worktree_registration(&cache_dir, &source, "attached");
        let point = LaunchPoint::Confirmation;
        let (verdict, barrier) =
            launch_after_registry_change(&app, view, "withdrawn", point, withdraw).await;
        assert_eq!(verdict, Err(PromptHookCheck::Stale));
        assert_eq!(barrier.counts(), (0, 0));
        assert!(!root.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_refuses_a_checkout_whose_source_ancestor_became_a_file() {
        use prompt_hook_launch_fixture::LaunchPoint;
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        let (outer, source) = (base.join("outer"), base.join("outer").join("source"));
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(&source).unwrap();
        write_prompt_config(&config, &["touch ran"]);
        // The engine cache, and so the checkout, sit outside the source's ancestors.
        let app = test_app(&config, &workspace, true).await;
        let root = publish_worktree_registration(&app.paths.cache_dir, &source, "attached").await;
        let view = attached_worktree_view(&app, &source, &root).await;
        // After capture, the source's parent directory is replaced by a regular file.
        let replace = || {
            fs::rename(&outer, base.join("moved")).unwrap();
            fs::write(&outer, "a regular file").unwrap();
            std::future::ready(())
        };
        let point = LaunchPoint::Confirmation;
        let (verdict, barrier) =
            launch_after_registry_change(&app, view, "ancestor", point, replace).await;
        assert_eq!(verdict, Err(PromptHookCheck::Stale));
        assert_eq!(barrier.counts(), (0, 0));
        assert!(!root.join("ran").exists());
        let gone = fs::metadata(&source).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotADirectory);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_refuses_a_checkout_rebound_outside_the_cache() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (app, source, root) = attached_worktree_app(&base, "touch ran").await;
        withdraw_worktree_registration(&app.paths.cache_dir, &source, "attached").await;
        // The attachment path now leads to a checkout under a look-alike registry elsewhere.
        let hash = root.parent().unwrap().file_name().unwrap().to_owned();
        let foreign = base.join("foreign").join(&hash);
        let checkout = foreign.join("attached");
        fs::create_dir_all(&checkout).unwrap();
        let registry = serde_json::json!({
            "schema_version": 1,
            "source_workspace_root": source,
            "project_hash": hash.to_str().unwrap(),
            "records": [{
                "meta": {
                    "id": "attached",
                    "kind": "chat",
                    "root": checkout,
                    "source_workspace_root": source,
                    "repo_root": source,
                    "enforce": true
                },
                "created_at": "test",
                "updated_at": "test",
                "references": []
            }]
        });
        fs::write(foreign.join("index.json"), registry.to_string()).unwrap();
        fs::remove_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&checkout, &root).unwrap();
        match PromptHookView::capture(
            &app,
            Some(source.clone()),
            Some((root.clone(), source.clone())),
            PromptHookCancellation::default(),
        )
        .await
        {
            Ok(view) => {
                let verdict = run_pinned_prompt_hooks(
                    app.clone(),
                    view,
                    HookPayload::new(
                        &HookEvent::UserPromptSubmit,
                        "rebound".into(),
                        String::new(),
                    ),
                    std::future::ready(()),
                    || std::future::ready(Some(())),
                )
                .await;
                panic!("a rebound checkout ran its hooks: {verdict:?}");
            }
            Err(error) => assert_eq!(error, PromptHookCaptureError::UnresolvedRegistration),
        }
        assert!(!checkout.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_refuses_a_redirected_registry_directory() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (app, source, root) = attached_worktree_app(&base, "touch ran").await;
        let capture = || {
            PromptHookView::capture(
                &app,
                Some(source.clone()),
                Some((root.clone(), source.clone())),
                PromptHookCancellation::default(),
            )
        };
        assert!(capture().await.is_ok());
        // The registry, its record and the checkout stay intact, reached through a symlink.
        let registry = root.parent().unwrap().to_path_buf();
        let elsewhere = base.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let moved = elsewhere.join(registry.file_name().unwrap());
        fs::rename(&registry, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &registry).unwrap();
        assert_eq!(
            capture().await.err(),
            Some(PromptHookCaptureError::UnresolvedRegistration)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_ignores_a_publication_completed_before_its_final_step() {
        use prompt_hook_launch_fixture::LaunchPoint;
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (app, source, root) = attached_worktree_app(&base, "cat >/dev/null; touch ran").await;
        let unrelated = base.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let cache_dir = app.paths.cache_dir.clone();
        let view = attached_worktree_view(&app, &source, &root).await;
        let publish = || publish_worktree_registration(&cache_dir, &unrelated, "unrelated");
        let (verdict, barrier) = launch_after_registry_change(
            &app,
            view,
            "published",
            LaunchPoint::FinalStep,
            || async {
                publish().await;
            },
        )
        .await;
        assert_eq!(verdict, Ok(ControlVerdict::Allow));
        assert_eq!((barrier.prepared(), barrier.counts()), (1, (1, 1)));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_spawns_once_while_an_unrelated_publication_waits() {
        use prompt_hook_launch_fixture::LaunchPoint;
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (app, source, root) = attached_worktree_app(&base, "cat >/dev/null; touch ran").await;
        let unrelated = base.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let cache_dir = app.paths.cache_dir.clone();
        let view = attached_worktree_view(&app, &source, &root).await;
        // An unrelated publication waits as the registry writer behind this test's reader.
        let revision = refact_worktrees::service::registry_revision(&cache_dir);
        let reader = revision
            .read_current()
            .await
            .expect("no publication in flight");
        let publication = tokio::spawn({
            let (cache_dir, unrelated) = (cache_dir.clone(), unrelated.clone());
            async move {
                publish_worktree_registration(&cache_dir, &unrelated, "unrelated").await;
            }
        });
        let queued = || async {
            let current = || refact_worktrees::service::registry_revision(&cache_dir);
            while current().try_read_current().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let launch =
            launch_after_registry_change(&app, view, "waiting", LaunchPoint::FinalStep, || async {
                tokio::time::timeout(Duration::from_secs(5), queued())
                    .await
                    .expect("the publication must wait as the registry writer");
            });
        let launched = tokio::time::timeout(Duration::from_secs(20), launch).await;
        drop(reader);
        publication.await.unwrap();
        let (verdict, barrier) = launched.expect("a waiting publication held up the launch");
        assert_eq!(verdict, Ok(ControlVerdict::Allow));
        assert_eq!((barrier.prepared(), barrier.counts()), (1, (1, 1)));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn worktree_prompt_hook_keeps_its_registration_when_the_registry_is_unreadable() {
        use prompt_hook_launch_fixture::LaunchPoint;
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (app, source, root) = attached_worktree_app(&base, "cat >/dev/null; touch ran").await;
        let unrelated = base.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let view = attached_worktree_view(&app, &source, &root).await;
        let cache_dir = app.paths.cache_dir.clone();
        // The registry moves on, and this chat's registry cannot be parsed when it is confirmed.
        let unreadable = || async {
            publish_worktree_registration(&cache_dir, &unrelated, "unrelated").await;
            fs::write(root.parent().unwrap().join("index.json"), b"{unreadable").unwrap();
        };
        let point = LaunchPoint::Confirmation;
        let (verdict, barrier) =
            launch_after_registry_change(&app, view, "unreadable", point, unreadable).await;
        assert_eq!(verdict, Ok(ControlVerdict::Allow));
        assert_eq!(barrier.counts(), (1, 1));
        assert!(root.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_launch_waits_its_turn_for_a_busy_session() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        write_prompt_config(&config, &["touch ran"]);
        let app = test_app(&config, &workspace, true).await;
        let view = isolated_prompt_view(
            &app,
            Some(workspace.clone()),
            PromptHookCancellation::default(),
        )
        .unwrap();
        let session = Arc::new(tokio::sync::Mutex::new(()));
        // Another task keeps releasing the session and taking it straight back.
        let busy = tokio::spawn({
            let session = session.clone();
            async move {
                loop {
                    let held = session.lock().await;
                    tokio::task::yield_now().await;
                    drop(held);
                }
            }
        });
        let run = super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(&HookEvent::UserPromptSubmit, "busy".into(), String::new()),
            std::future::ready(()),
            || {
                let session = session.clone();
                async move {
                    drop(session.lock().await);
                    Ok::<_, PromptHookCheck>(())
                }
            },
        );
        let verdict = tokio::time::timeout(Duration::from_secs(10), run).await;
        busy.abort();
        let verdict = verdict.expect("a busy session must not starve the launch");
        assert_eq!(verdict, Ok(ControlVerdict::Allow));
        assert!(workspace.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_stop_while_retaking_a_busy_session_spawns_nothing() {
        use prompt_hook_launch_fixture::{Barrier, LaunchPoint};
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        write_prompt_config(&config, &["touch ran"]);
        let app = test_app(&config, &workspace, true).await;
        let cancellation = PromptHookCancellation::default();
        let view =
            isolated_prompt_view(&app, Some(workspace.clone()), cancellation.clone()).unwrap();
        let barrier = Barrier::install_matching("retake", Some("never-paused"));
        barrier.arm(LaunchPoint::FinalStep);
        let session = tokio::sync::Mutex::new(());
        let run = super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(&HookEvent::UserPromptSubmit, "retake".into(), String::new()),
            std::future::ready(()),
            || async {
                drop(session.lock().await);
                Ok::<_, PromptHookCheck>(())
            },
        );
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("the launch must reach its final step"),
            _ = barrier.reached(LaunchPoint::FinalStep) => {}
        }
        let _held = session.lock().await;
        barrier.resume(LaunchPoint::FinalStep);
        tokio::select! {
            _ = &mut run => panic!("the final take must wait for the busy session"),
            _ = barrier.authority_waiting() => {}
        }
        cancellation.cancel();
        let verdict = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap();
        assert_eq!(
            verdict,
            Ok(ControlVerdict::Deny(CANCELLED_PROMPT_HOOK.into()))
        );
        assert_eq!(barrier.counts(), (0, 0));
        assert!(!workspace.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn completed_prompt_denial_outranks_a_cancelled_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        let denial = "echo 'denied second' >&2; exit 2";
        write_prompt_config(&config, &["touch never", denial]);
        let app = test_app(&config, &workspace, true).await;
        let cancellation = PromptHookCancellation::default();
        let view =
            isolated_prompt_view(&app, Some(workspace.clone()), cancellation.clone()).unwrap();
        let barrier =
            prompt_hook_launch_fixture::Barrier::install_matching("ranked", Some("touch never"));
        let run = tokio::spawn(super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(&HookEvent::UserPromptSubmit, "ranked".into(), String::new()),
            std::future::ready(()),
            || std::future::ready(Ok::<_, PromptHookCheck>(())),
        ));
        // The first hook waits before its launch while the second one completes its denial.
        let reached = async {
            barrier.entered().await;
            barrier.completed().await;
        };
        tokio::time::timeout(Duration::from_secs(5), reached)
            .await
            .unwrap();
        cancellation.cancel();
        let verdict = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verdict, Ok(ControlVerdict::Deny("denied second".into())));
        let recorded = hook_activity()
            .recent(HOOK_ACTIVITY_CAPACITY)
            .into_iter()
            .find(|record| record.reason.as_deref() == Some("denied second"))
            .expect("the completed denial is recorded");
        assert_eq!(recorded.decided_by.as_deref(), Some(denial));
        assert!(!workspace.join("never").exists());
    }

    #[test]
    fn prompt_hook_cancelled_runs_rank_after_completed_denials() {
        let hook = |command: &str| make_hook_config(HookEvent::UserPromptSubmit, None, command);
        // A cancelled run keeps its cancellation even when killing it fails.
        let reap = || io::Error::other("reap failed");
        assert_eq!(
            failed_cleanup(RawHookOutcome::Cancelled, reap()),
            RawHookOutcome::Cancelled
        );
        assert!(matches!(
            failed_cleanup(RawHookOutcome::Timeout, reap()),
            RawHookOutcome::Failed(_)
        ));
        let (configs, outcomes) = rank_prompt_outcomes(vec![
            (
                hook("cancelled"),
                ControlOutcome::Deny(CANCELLED_PROMPT_HOOK.into()),
                true,
            ),
            (hook("denied"), ControlOutcome::Deny("denied".into()), false),
        ]);
        let decision = resolve_control_decision(&outcomes);
        assert_eq!(decision.verdict, ControlVerdict::Deny("denied".into()));
        assert_eq!(configs[decision.decided_by.unwrap()].command, "denied");
    }

    #[cfg(unix)]
    #[test]
    fn worktree_registry_read_tells_a_missing_source_from_an_unreadable_one() {
        use crate::files_correction::{registered_worktree_project_mappings, ProjectRegistry};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (locked, source) = (base.join("locked"), base.join("locked").join("source"));
        fs::create_dir_all(&source).unwrap();
        let hash = refact_worktrees::service::project_hash_for_path(&source);
        let registry = base.join("worktrees").join(&hash);
        let root = registry.join("attached");
        fs::create_dir_all(&root).unwrap();
        let record = serde_json::json!({
            "meta": {
                "id": "attached",
                "kind": "chat",
                "root": root,
                "source_workspace_root": source,
                "repo_root": source,
                "enforce": true
            },
            "created_at": "test",
            "updated_at": "test",
            "references": []
        });
        let body = serde_json::json!({
            "schema_version": 1,
            "source_workspace_root": source,
            "project_hash": hash,
            "records": [record]
        });
        fs::write(registry.join("index.json"), body.to_string()).unwrap();
        let read = || registered_worktree_project_mappings(&registry);
        assert!(matches!(read(), Ok(ProjectRegistry::Mappings(found)) if found.len() == 1));
        // A source that cannot be checked is a read error, not a withdrawal.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = read();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(unreadable.is_err());
        }
        // A source or registry under an ancestor that is now a regular file is gone too.
        let moved = base.join("moved");
        for ancestor in [locked.clone(), base.join("worktrees")] {
            fs::rename(&ancestor, &moved).unwrap();
            fs::write(&ancestor, "a regular file").unwrap();
            let gone = read();
            fs::remove_file(&ancestor).unwrap();
            fs::rename(&moved, &ancestor).unwrap();
            assert!(
                matches!(gone, Ok(ProjectRegistry::Absent)),
                "{}",
                ancestor.display()
            );
        }
        assert!(matches!(read(), Ok(ProjectRegistry::Mappings(found)) if found.len() == 1));
        // A source that is gone withdraws its records, as does a missing registry.
        fs::remove_dir_all(&source).unwrap();
        assert!(matches!(read(), Ok(ProjectRegistry::Absent)));
        fs::remove_file(registry.join("index.json")).unwrap();
        assert!(matches!(read(), Ok(ProjectRegistry::Absent)));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_capture_refuses_a_project_swapped_after_its_hooks_were_read() {
        use prompt_hook_launch_fixture::{ObserverGuard, Observed};
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, project) = (base.join("config"), base.join("project"));
        let (other, moved) = (base.join("other"), base.join("moved"));
        for dir in [&config, &project, &other] {
            fs::create_dir(dir).unwrap();
        }
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            base.join("cache"),
            config.clone(),
        )
        .await;
        let hooks = &mut Arc::get_mut(&mut gcx).unwrap().hooks_config;
        hooks.enabled = true;
        hooks.trusted_projects = vec![project.to_string_lossy().into_owned()];
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
        let app = AppState::from_gcx(gcx).await;
        write_prompt_config(&project.join(".refact"), &["touch ran"]);
        let capture = || {
            PromptHookView::capture(
                &app,
                Some(project.clone()),
                None,
                PromptHookCancellation::default(),
            )
        };
        let run = |view| {
            let payload = HookPayload::new(
                &HookEvent::UserPromptSubmit,
                "swapped".into(),
                String::new(),
            );
            let check = || std::future::ready(Some(()));
            run_pinned_prompt_hooks(app.clone(), view, payload, std::future::ready(()), check)
        };
        // Unchanged, the project's own hooks run in the project.
        assert_eq!(run(capture().await.unwrap()).await, ControlVerdict::Allow);
        assert!(project.join("ran").exists());
        fs::remove_file(project.join("ran")).unwrap();
        // Swap another directory in under the project path once the project's hooks are read.
        let _swap = ObserverGuard::install(Observed::ConfigsRead, &project, {
            let (project, other, moved) = (project.clone(), other.clone(), moved.clone());
            let swapped = std::sync::atomic::AtomicBool::new(false);
            move || {
                if !swapped.swap(true, Ordering::SeqCst) {
                    fs::rename(&project, &moved).unwrap();
                    fs::rename(&other, &project).unwrap();
                }
            }
        });
        match capture().await {
            Ok(view) => panic!("the swapped project ran its hooks: {:?}", run(view).await),
            Err(error) => assert!(error.to_string().contains("project directory changed")),
        }
        assert!(!project.join("ran").exists() && !moved.join("ran").exists());
    }

    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_capture_reads_the_workspace_list_off_the_async_thread() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        let app = test_app(&config, &workspace, true).await;
        // Hold the workspace list on another thread until the test lets it go.
        let folders = app.workspace.documents_state.workspace_folders.clone();
        let (held, holding) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _folders = folders.lock().unwrap();
            held.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(3)).is_ok()
        });
        holding.recv().unwrap();
        // A pinned chat never reads the list.
        let pinned = PromptHookView::capture(
            &app,
            Some(workspace.clone()),
            None,
            PromptHookCancellation::default(),
        )
        .await;
        assert!(pinned.is_ok());
        // An unpinned chat reads it off the async thread, so Stop still ends the capture.
        let cancellation = PromptHookCancellation::default();
        let unpinned = PromptHookView::capture(&app, None, None, cancellation.clone());
        tokio::pin!(unpinned);
        assert!(futures::poll!(&mut unpinned).is_pending());
        cancellation.cancel();
        let unpinned = tokio::time::timeout(Duration::from_secs(1), unpinned).await;
        let _ = release.send(());
        assert!(
            holder.join().unwrap(),
            "the list was released by the test, not a timeout"
        );
        assert!(matches!(
            unpinned,
            Ok(Err(PromptHookCaptureError::Cancelled))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn completed_prompt_denial_outlasts_a_sibling_refusal() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        let denial = "echo 'denied first' >&2; touch denied; exit 2";
        write_prompt_config(&config, &[denial, "touch sibling"]);
        let app = test_app(&config, &workspace, true).await;
        let view = isolated_prompt_view(
            &app,
            Some(workspace.clone()),
            PromptHookCancellation::default(),
        )
        .unwrap();
        let barrier =
            prompt_hook_launch_fixture::Barrier::install_matching("sibling", Some("touch sibling"));
        let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let run = tokio::spawn(super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(
                &HookEvent::UserPromptSubmit,
                "sibling".into(),
                String::new(),
            ),
            std::future::ready(()),
            {
                let refuse = refuse.clone();
                move || {
                    std::future::ready(match refuse.load(Ordering::SeqCst) {
                        true => Err(PromptHookCheck::Stale),
                        false => Ok(()),
                    })
                }
            },
        ));
        // The sibling waits before its launch while the denying hook runs.
        tokio::time::timeout(Duration::from_secs(5), barrier.entered())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !workspace.join("denied").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the denying hook did not launch");
        refuse.store(true, Ordering::SeqCst);
        barrier.release();
        let verdict = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verdict, Ok(ControlVerdict::Deny("denied first".into())));
        assert!(!workspace.join("sibling").exists());
        let recorded = hook_activity()
            .recent(HOOK_ACTIVITY_CAPACITY)
            .into_iter()
            .find(|record| record.decided_by.as_deref() == Some(denial))
            .expect("the completed denial is recorded");
        assert_eq!(
            (recorded.verdict, recorded.runs.len()),
            (HookVerdictTag::Deny, 1)
        );
    }

    /// The bytes `write_prompt_config` writes for these commands.
    fn hook_config_bytes(commands: &[&str]) -> Vec<u8> {
        let hooks: Vec<_> = commands
            .iter()
            .map(|command| serde_json::json!({"type": "command", "command": command}))
            .collect();
        serde_json::json!({"hooks": {"UserPromptSubmit": [{"hooks": hooks}]}})
            .to_string()
            .into_bytes()
    }

    /// Saves a config the way editors do: a temp file renamed over it.
    fn save_hook_config(path: &Path, bytes: &[u8]) {
        fs::write(path.with_extension("tmp"), bytes).unwrap();
        fs::rename(path.with_extension("tmp"), path).unwrap();
    }

    /// Saves `path` at `phase` of its reads whenever `save` returns bytes for the read's number.
    fn save_during_reads(
        path: &Path,
        phase: prompt_hook_launch_fixture::ConfigPhase,
        save: impl Fn(usize) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> prompt_hook_launch_fixture::ConfigObserverGuard {
        let (target, reads) = (path.to_path_buf(), std::sync::atomic::AtomicUsize::new(0));
        prompt_hook_launch_fixture::ConfigObserverGuard::install(path, move |seen| {
            if seen == phase {
                if let Some(bytes) = save(reads.fetch_add(1, Ordering::SeqCst) + 1) {
                    save_hook_config(&target, &bytes);
                }
            }
        })
    }

    fn hook_commands(loaded: Result<PromptHookMetadata, &'static str>) -> Vec<String> {
        loaded
            .unwrap()
            .hooks
            .into_iter()
            .map(|hook| hook.command)
            .collect()
    }

    fn enabled_hooks() -> HooksConfig {
        HooksConfig {
            enabled: true,
            ..HooksConfig::default()
        }
    }

    #[test]
    fn prompt_hook_config_settles_identical_concurrent_saves() {
        use prompt_hook_launch_fixture::ConfigPhase;
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dunce::canonicalize(dir.path()).unwrap();
        let path = config_dir.join("hooks.yaml");
        let settled = b"hooks: { UserPromptSubmit: [{hooks: [{command: echo settled}]}]}";
        for (body, valid) in [(&settled[..], true), (&b"hooks: [\n"[..], false)] {
            fs::write(&path, body).unwrap();
            for saves in [0, 1, 2, 3] {
                let identical = body.to_vec();
                let _saves = save_during_reads(&path, ConfigPhase::Read, move |read| {
                    (read <= saves).then(|| identical.clone())
                });
                let loaded =
                    load_prompt_hook_files(None, &enabled_hooks(), &config_dir, None, None);
                if valid {
                    assert_eq!(hook_commands(loaded), ["echo settled"], "{saves} saves");
                } else {
                    assert!(
                        loaded.is_err(),
                        "a malformed config fails closed after {saves} saves"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_config_survives_an_atomic_save_after_open() {
        use prompt_hook_launch_fixture::ConfigPhase;
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        write_prompt_config(&config, &["exit 0"]);
        let app = test_app(&config, &workspace, true).await;
        let path = config.join("hooks.yaml");
        let saved = hook_config_bytes(&["echo 'denied by the save' >&2; exit 2"]);
        // A save lands right after the config is opened: the opened copy is one whole version.
        let save = save_during_reads(&path, ConfigPhase::Opened, {
            let saved = saved.clone();
            move |read| (read == 1).then(|| saved.clone())
        });
        let opened = load_prompt_hook_files(None, &enabled_hooks(), &config, None, None);
        assert_eq!(hook_commands(opened), ["exit 0"]);
        drop(save);
        save_hook_config(&path, &hook_config_bytes(&["exit 0"]));
        // The same race during a Send's capture still lets the Send run a real verdict.
        let _save = save_during_reads(&path, ConfigPhase::Opened, move |read| {
            (read == 1).then(|| saved.clone())
        });
        let capture = || {
            PromptHookView::capture(
                &app,
                Some(workspace.clone()),
                None,
                PromptHookCancellation::default(),
            )
        };
        let view = capture().await.unwrap();
        assert_eq!(
            run_pinned_prompt_hooks(
                app.clone(),
                view,
                HookPayload::new(&HookEvent::UserPromptSubmit, "opened".into(), String::new()),
                std::future::ready(()),
                || std::future::ready(Some(())),
            )
            .await,
            ControlVerdict::Deny("denied by the save".into())
        );
        // A config that stays hard-linked is still refused.
        fs::hard_link(&path, config.join("linked.yaml")).unwrap();
        assert!(capture().await.is_err());
    }

    #[test]
    fn prompt_hook_config_race_reads_the_version_on_disk_not_an_older_commit() {
        use prompt_hook_launch_fixture::ConfigPhase;
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dunce::canonicalize(dir.path()).unwrap();
        let path = config_dir.join("hooks.yaml");
        write_prompt_config(&config_dir, &["exit 0"]);
        let settings = enabled_hooks();
        let cache = PromptHookMetadataCache::default();
        let current =
            || current_prompt_hook_metadata(Some(&cache), None, &settings, &config_dir, None);
        assert_eq!(current().unwrap().hooks.len(), 1);
        // v2 adds a denial and is saved unobserved; v3 lands while v2 is being read.
        let denial = "echo 'denied by v2' >&2; exit 2";
        save_hook_config(&path, &hook_config_bytes(&["exit 0", denial]));
        let v3 = hook_config_bytes(&["exit 0"]);
        let _save = save_during_reads(&path, ConfigPhase::Read, move |read| {
            (read == 2).then(|| v3.clone())
        });
        let commands: Vec<_> = current()
            .unwrap()
            .hooks
            .iter()
            .map(|hook| hook.command.clone())
            .collect();
        assert_eq!(commands, ["exit 0", denial]);
    }

    #[test]
    fn prompt_hook_config_commit_ignores_a_delayed_older_read() {
        use prompt_hook_launch_fixture::{ConfigObserverGuard, ConfigPhase};
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dunce::canonicalize(dir.path()).unwrap();
        let path = config_dir.join("hooks.yaml");
        write_prompt_config(&config_dir, &["exit 0"]);
        let cache = Arc::new(PromptHookMetadataCache::default());
        // The first read of the file holds its commit until the test lets it go.
        let (held, holding) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (held, released) = (Mutex::new(held), Mutex::new(released));
        let commits = std::sync::atomic::AtomicUsize::new(0);
        let _hold = ConfigObserverGuard::install(&path, move |phase| {
            if phase == ConfigPhase::Commit && commits.fetch_add(1, Ordering::SeqCst) == 0 {
                held.lock().unwrap().send(()).unwrap();
                released.lock().unwrap().recv().unwrap();
            }
        });
        let delayed = std::thread::spawn({
            let (cache, config_dir) = (cache.clone(), config_dir.clone());
            move || {
                load_prompt_hook_files(None, &enabled_hooks(), &config_dir, None, Some(&*cache))
                    .map(|loaded| loaded.hooks.len())
            }
        });
        holding.recv().unwrap();
        // A newer denial is saved and committed while the older read waits to commit.
        let denial = "echo 'denied by v2' >&2; exit 2";
        save_hook_config(&path, &hook_config_bytes(&[denial]));
        let newer =
            load_prompt_hook_files(None, &enabled_hooks(), &config_dir, None, Some(&*cache));
        assert_eq!(hook_commands(newer), [denial]);
        release.send(()).unwrap();
        assert_eq!(delayed.join().unwrap(), Ok(1));
        assert_eq!(
            cache.committed_file(&path).unwrap().hooks[0].command,
            denial
        );
    }

    #[test]
    fn prompt_hook_config_commit_order_follows_the_version_each_read_opened() {
        use prompt_hook_launch_fixture::{ConfigObserverGuard, ConfigPhase};
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dunce::canonicalize(dir.path()).unwrap();
        let path = config_dir.join("hooks.yaml");
        write_prompt_config(&config_dir, &["exit 0"]);
        let cache = Arc::new(PromptHookMetadataCache::default());
        let load = |cache: Arc<PromptHookMetadataCache>, config_dir: PathBuf| {
            std::thread::spawn(move || {
                let (settings, cache) = (enabled_hooks(), Some(&*cache));
                hook_commands(load_prompt_hook_files(
                    None,
                    &settings,
                    &config_dir,
                    None,
                    cache,
                ))
            })
        };
        // The first read waits before it opens the file; the first commit waits before it commits.
        let (opening, opening_rx) = std::sync::mpsc::channel();
        let (open, open_rx) = std::sync::mpsc::channel::<()>();
        let (committing, committing_rx) = std::sync::mpsc::channel();
        let (commit, commit_rx) = std::sync::mpsc::channel::<()>();
        // Each gate holds only the reader that reaches it first.
        let gates = [
            Mutex::new((opening, open_rx)),
            Mutex::new((committing, commit_rx)),
        ];
        let seen = [(); 2].map(|_| std::sync::atomic::AtomicUsize::new(0));
        let _gate = ConfigObserverGuard::install(&path, move |phase| {
            let gate = match phase {
                ConfigPhase::BeforeOpen => 0,
                ConfigPhase::Commit => 1,
                _ => return,
            };
            if seen[gate].fetch_add(1, Ordering::SeqCst) == 0 {
                let gate = gates[gate].lock().unwrap();
                gate.0.send(()).unwrap();
                gate.1.recv().unwrap();
            }
        });
        // A starts first but waits before opening; B opens v1 and waits before committing it.
        let late = load(cache.clone(), config_dir.clone());
        opening_rx.recv().unwrap();
        let early = load(cache.clone(), config_dir.clone());
        committing_rx.recv().unwrap();
        // v2 is saved; A opens and commits it, then B commits the v1 it read before the save.
        let denial = "echo 'denied by v2' >&2; exit 2";
        save_hook_config(&path, &hook_config_bytes(&[denial]));
        open.send(()).unwrap();
        assert_eq!(late.join().unwrap(), [denial]);
        commit.send(()).unwrap();
        assert_eq!(early.join().unwrap(), ["exit 0"]);
        assert_eq!(
            cache.committed_file(&path).unwrap().hooks[0].command,
            denial
        );
        // A torn read that starts on v2 still falls back to v2's committed hooks.
        let _tear = ConfigObserverGuard::install(&path, {
            let target = path.clone();
            move |phase| {
                if phase == ConfigPhase::Read {
                    fs::write(
                        &target,
                        hook_config_bytes(&["echo torn by an in-place save"]),
                    )
                    .unwrap();
                }
            }
        });
        let torn = load_prompt_hook_files(None, &enabled_hooks(), &config_dir, None, Some(&*cache));
        assert_eq!(hook_commands(torn), [denial]);
    }

    #[test]
    fn prompt_hook_config_saved_between_order_and_recheck_is_not_committed() {
        use prompt_hook_launch_fixture::ConfigPhase;
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dunce::canonicalize(dir.path()).unwrap();
        let path = config_dir.join("hooks.yaml");
        write_prompt_config(&config_dir, &["exit 0"]);
        let cache = PromptHookMetadataCache::default();
        let settings = enabled_hooks();
        let load = || {
            hook_commands(load_prompt_hook_files(
                None,
                &settings,
                &config_dir,
                None,
                Some(&cache),
            ))
        };
        // v2 is saved after the read of v1 took its order and before it rechecks the path.
        let denial = "echo 'denied by v2' >&2; exit 2";
        let save = save_during_reads(&path, ConfigPhase::Ordered, {
            let v2 = hook_config_bytes(&[denial]);
            move |read| (read == 1).then(|| v2.clone())
        });
        assert_eq!(load(), ["exit 0"]);
        drop(save);
        // That copy of v1 served its own read only: it is never committed over v2.
        assert!(cache.committed_file(&path).is_none());
        assert_eq!(load(), [denial]);
        assert_eq!(
            cache.committed_file(&path).unwrap().hooks[0].command,
            denial
        );
    }

    #[test]
    fn prompt_hook_config_survives_a_delete_and_recreate_but_not_a_deletion() {
        use prompt_hook_launch_fixture::{ConfigObserverGuard, ConfigPhase};
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dunce::canonicalize(dir.path()).unwrap();
        let path = config_dir.join("hooks.yaml");
        let settings = enabled_hooks();
        write_prompt_config(&config_dir, &["echo kept"]);
        // Deleted while it is read, before a save recreates it: the opened copy is one version.
        let delete = ConfigObserverGuard::install(&path, {
            let (target, deleted) = (path.clone(), std::sync::atomic::AtomicBool::new(false));
            move |phase| {
                if phase == ConfigPhase::Read && !deleted.swap(true, Ordering::SeqCst) {
                    fs::remove_file(&target).unwrap();
                }
            }
        });
        let read = load_prompt_hook_files(None, &settings, &config_dir, None, None);
        assert_eq!(hook_commands(read), ["echo kept"]);
        drop(delete);
        // An absence seen while a save recreates the file is looked at again before it counts.
        write_prompt_config(&config_dir, &["echo recreated"]);
        let cache = PromptHookMetadataCache::default();
        let load = || load_prompt_hook_files(None, &settings, &config_dir, None, Some(&cache));
        assert_eq!(hook_commands(load()), ["echo recreated"]);
        fs::remove_file(&path).unwrap();
        let recreate = ConfigObserverGuard::install(&path, {
            let (target, recreated) = (path.clone(), std::sync::atomic::AtomicBool::new(false));
            let bytes = hook_config_bytes(&["echo recreated"]);
            move |phase| {
                if phase == ConfigPhase::Absent && !recreated.swap(true, Ordering::SeqCst) {
                    fs::write(&target, &bytes).unwrap();
                }
            }
        });
        assert_eq!(hook_commands(load()), ["echo recreated"]);
        drop(recreate);
        // A real deletion stops the hook at the next read.
        fs::remove_file(&path).unwrap();
        assert!(load().unwrap().hooks.is_empty());
    }

    #[test]
    fn prompt_hook_config_falls_back_only_to_the_version_a_torn_read_started_on() {
        use prompt_hook_launch_fixture::{ConfigObserverGuard, ConfigPhase};
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dunce::canonicalize(dir.path()).unwrap();
        let path = config_dir.join("hooks.yaml");
        let settings = enabled_hooks();
        write_prompt_config(&config_dir, &["echo committed"]);
        let cache = PromptHookMetadataCache::default();
        let load = || load_prompt_hook_files(None, &settings, &config_dir, None, Some(&cache));
        assert_eq!(hook_commands(load()), ["echo committed"]);
        // Every read is torn by an in-place rewrite of a different length.
        let _tear = ConfigObserverGuard::install(&path, {
            let (target, tears) = (path.clone(), std::sync::atomic::AtomicUsize::new(0));
            move |phase| {
                if phase == ConfigPhase::Read {
                    let torn = "echo torn".repeat(tears.fetch_add(1, Ordering::SeqCst) + 2);
                    fs::write(&target, hook_config_bytes(&[&torn])).unwrap();
                }
            }
        });
        // A torn read that started on the committed version may use its committed hooks.
        assert_eq!(hook_commands(load()), ["echo committed"]);
        // One that started on a version never committed is not given an older one.
        assert!(load().is_err());
    }

    /// A Send authority the test holds; a launch signals `waiting` before it blocks on it.
    #[cfg(unix)]
    #[derive(Default)]
    struct HeldAuthority {
        session: tokio::sync::Mutex<()>,
        waiting: tokio::sync::Notify,
        started: std::sync::atomic::AtomicBool,
    }

    #[cfg(unix)]
    impl HeldAuthority {
        /// After `on_start`, every check waits for the session the test may be holding.
        async fn check(&self) -> Result<(), PromptHookCheck> {
            if self.started.load(Ordering::Relaxed) {
                self.waiting.notify_one();
                drop(self.session.lock().await);
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    fn write_prompt_config_with_timeout(dir: &Path, command: &str, timeout: u64) {
        fs::create_dir_all(dir).unwrap();
        let hook = serde_json::json!({"type": "command", "command": command, "timeout": timeout});
        let body = serde_json::json!({"hooks": {"UserPromptSubmit": [{"hooks": [hook]}]}});
        fs::write(dir.join("hooks.yaml"), body.to_string()).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_runs_its_captured_scope_across_workspace_changes() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, project) = (base.join("config"), base.join("project"));
        let other = base.join("other");
        for dir in [&project, &other] {
            fs::create_dir(dir).unwrap();
        }
        write_prompt_config(
            &config,
            &["cat >/dev/null; echo 'denied by fixture' >&2; exit 2"],
        );
        let app = test_app(&config, &project, true).await;
        let folders = app.workspace.documents_state.workspace_folders.clone();
        for removed in [&other, &project] {
            *folders.lock().unwrap() = vec![project.clone(), other.clone()];
            let view = isolated_prompt_view(
                &app,
                Some(project.clone()),
                PromptHookCancellation::default(),
            )
            .unwrap();
            let barrier = prompt_hook_launch_fixture::Barrier::install_matching("scope", None);
            let run = tokio::spawn(run_pinned_prompt_hooks(
                app.clone(),
                view,
                HookPayload::new(&HookEvent::UserPromptSubmit, "scope".into(), String::new()),
                std::future::ready(()),
                || std::future::ready(Some(())),
            ));
            tokio::time::timeout(Duration::from_secs(5), barrier.entered())
                .await
                .unwrap();
            folders.lock().unwrap().retain(|folder| folder != removed);
            barrier.release();
            let verdict = tokio::time::timeout(Duration::from_secs(10), run)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                verdict,
                ControlVerdict::Deny("denied by fixture".into()),
                "{removed:?} left the workspace"
            );
            assert_eq!(barrier.counts(), (1, 1));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_timeout_covers_only_the_hook_process() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        write_prompt_config_with_timeout(&config, "exit 0", 1);
        let app = test_app(&config, &workspace, true).await;
        let view = isolated_prompt_view(
            &app,
            Some(workspace.clone()),
            PromptHookCancellation::default(),
        )
        .unwrap();
        let authority = HeldAuthority::default();
        let held = authority.session.lock().await;
        let run = super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(
                &HookEvent::UserPromptSubmit,
                "timeout".into(),
                String::new(),
            ),
            async { authority.started.store(true, Ordering::Relaxed) },
            || authority.check(),
        );
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("the launch must wait for the held authority"),
            _ = authority.waiting.notified() => {}
        }
        // Outlast the one-second hook timeout while the launch still waits for authority.
        tokio::select! {
            verdict = &mut run => panic!("the wait consumed the hook timeout: {verdict:?}"),
            _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
        }
        drop(held);
        assert_eq!(run.await, Ok(ControlVerdict::Allow));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_waits_for_authority_before_taking_a_permit() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        write_prompt_config(&config, &["cat >/dev/null; exit 0"]);
        let app = test_app(&config, &workspace, true).await;
        let view = isolated_prompt_view(
            &app,
            Some(workspace.clone()),
            PromptHookCancellation::default(),
        )
        .unwrap();
        let barrier =
            prompt_hook_launch_fixture::Barrier::install_matching("permit", Some("never-paused"));
        let authority = HeldAuthority::default();
        let held = authority.session.lock().await;
        let run = super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(&HookEvent::UserPromptSubmit, "permit".into(), String::new()),
            async { authority.started.store(true, Ordering::Relaxed) },
            || authority.check(),
        );
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("the launch must wait for the held authority"),
            _ = authority.waiting.notified() => {}
        }
        assert_eq!(
            barrier.permits(),
            0,
            "a shared permit was pinned while waiting"
        );
        drop(held);
        assert_eq!(run.await, Ok(ControlVerdict::Allow));
        assert_eq!((barrier.permits(), barrier.counts()), (1, (1, 1)));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_rechecks_its_cwd_after_waiting_for_authority() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        let moved = base.join("moved");
        fs::create_dir(&workspace).unwrap();
        write_prompt_config(&config, &["touch ran"]);
        let app = test_app(&config, &workspace, true).await;
        let view = isolated_prompt_view(
            &app,
            Some(workspace.clone()),
            PromptHookCancellation::default(),
        )
        .unwrap();
        let barrier =
            prompt_hook_launch_fixture::Barrier::install_matching("cwd", Some("never-paused"));
        let authority = HeldAuthority::default();
        let held = authority.session.lock().await;
        let run = super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(&HookEvent::UserPromptSubmit, "cwd".into(), String::new()),
            async { authority.started.store(true, Ordering::Relaxed) },
            || authority.check(),
        );
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("the launch must wait for the held authority"),
            _ = authority.waiting.notified() => {}
        }
        // Replace the pinned cwd while the launch waits.
        fs::rename(&workspace, &moved).unwrap();
        fs::create_dir(&workspace).unwrap();
        drop(held);
        assert_eq!(run.await, Err(PromptHookCheck::Stale));
        assert_eq!(barrier.counts(), (0, 0));
        assert!(!workspace.join("ran").exists() && !moved.join("ran").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(permission_decision_hooks)]
    async fn prompt_hook_stop_while_waiting_for_authority_spawns_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (config, workspace) = (base.join("config"), base.join("workspace"));
        fs::create_dir(&workspace).unwrap();
        write_prompt_config(&config, &["touch ran"]);
        let app = test_app(&config, &workspace, true).await;
        let cancellation = PromptHookCancellation::default();
        let view =
            isolated_prompt_view(&app, Some(workspace.clone()), cancellation.clone()).unwrap();
        let barrier =
            prompt_hook_launch_fixture::Barrier::install_matching("stopped", Some("never-paused"));
        let authority = HeldAuthority::default();
        let _held = authority.session.lock().await;
        let run = super::run_pinned_prompt_hooks(
            app.clone(),
            view,
            HookPayload::new(
                &HookEvent::UserPromptSubmit,
                "stopped".into(),
                String::new(),
            ),
            async { authority.started.store(true, Ordering::Relaxed) },
            || authority.check(),
        );
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("the launch must wait for the held authority"),
            _ = authority.waiting.notified() => {}
        }
        cancellation.cancel();
        let verdict = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap();
        assert_eq!(
            verdict,
            Ok(ControlVerdict::Deny(CANCELLED_PROMPT_HOOK.into()))
        );
        assert_eq!((barrier.permits(), barrier.counts()), (0, (0, 0)));
        assert!(!workspace.join("ran").exists());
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
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "sleep 5 & echo $! > member; exit 17"]);
        configure_prompt_command(&mut command, None);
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

    #[test]
    fn counted_hooks_read_worktree_mappings_only_for_a_project_hook_and_once() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let (own, other) = (base.join("own"), base.join("other"));
        for dir in [&own, &other] {
            fs::create_dir(dir).unwrap();
        }
        let project = own.to_string_lossy().into_owned();
        let loads = std::sync::atomic::AtomicUsize::new(0);
        let load = || {
            loads.fetch_add(1, Ordering::Relaxed);
            crate::files_correction::WorktreePathMappings::default()
        };
        let hook = |source| HookConfig {
            source,
            ..make_hook_config(HookEvent::PreToolUse, None, "hook")
        };
        let global = [
            hook(CommandSource::GlobalRefact),
            hook(CommandSource::GlobalClaude),
        ];
        assert_eq!(counted_hooks(&global, &project, load), [0, 1]);
        assert_eq!(
            loads.load(Ordering::Relaxed),
            0,
            "global hooks need no mappings"
        );
        let mixed = [
            hook(CommandSource::GlobalRefact),
            hook(CommandSource::ProjectRefact(own.clone())),
            hook(CommandSource::ProjectClaude(own.clone())),
            hook(CommandSource::ProjectRefact(other.clone())),
        ];
        assert_eq!(counted_hooks(&mixed, &project, load), [0, 1, 2]);
        assert_eq!(
            loads.load(Ordering::Relaxed),
            1,
            "read once for all the project hooks"
        );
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
    async fn reaped_within(pid: libc::pid_t, limit: Duration) -> bool {
        let gone = || {
            let probed = unsafe { libc::kill(pid, 0) };
            probed < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        };
        tokio::time::timeout(limit, async {
            while !gone() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    #[cfg(unix)]
    fn single_hook(command: &str, timeout: u64) -> (HookConfig, HookPayload, HookLimits) {
        let mut config = make_hook_config(HookEvent::PreToolUse, None, command);
        config.timeout = Some(timeout);
        let payload = make_payload(&HookEvent::PreToolUse, Some("shell"));
        let limits = HookLimits {
            default_timeout_secs: timeout,
            max_output_bytes: 2048,
            max_recursion_depth: 2,
        };
        (config, payload, limits)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn single_hook_joins_the_engine_group_only_in_the_terminal_foreground() {
        let tmp = tempfile::tempdir().unwrap();
        for (foreground, mode) in [(true, "foreground"), (false, "background")] {
            let pid_file = tmp.path().join(mode);
            let command = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
            let (config, payload, limits) = single_hook(&command, 60);
            HOOK_TERMINAL_FOREGROUND
                .scope(foreground, async {
                    let mut run = Box::pin(run_single_hook(&config, &payload, &limits, None));
                    let pid = tokio::select! {
                        outcome = &mut run => panic!("the hook must still be running: {outcome:?}"),
                        pid = prompt_hook_wait_for_pid(&pid_file) => pid,
                    };
                    let expected = if foreground {
                        unsafe { libc::getpgrp() }
                    } else {
                        pid
                    };
                    assert_eq!(unsafe { libc::getpgid(pid) }, expected, "{mode} hook group");
                    drop(run);
                    assert!(
                        reaped_within(pid, Duration::from_secs(10)).await,
                        "a dropped {mode} hook must not leave its process running"
                    );
                })
                .await;
        }
    }

    #[tokio::test]
    async fn hooks_never_load_from_the_developers_home_in_tests() {
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let app = test_app(config.path(), workspace.path(), true).await;
        let Some(home) = home::home_dir() else {
            return;
        };
        let claude = home.join(".claude");
        assert!(get_ext_dirs(app.clone())
            .await
            .global_dirs
            .contains(&claude));
        assert!(!hook_ext_dirs(app).await.global_dirs.contains(&claude));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn single_hook_that_never_reads_a_large_payload_ends_at_its_timeout() {
        let (config, mut payload, limits) = single_hook("sleep 30", 2);
        // Far beyond any pipe buffer, so writing it blocks for as long as the hook does not read.
        payload.tool_input = Some(serde_json::Value::String("x".repeat(2 << 20)));
        let run = tokio::time::timeout(
            Duration::from_secs(10),
            run_single_hook(&config, &payload, &limits, None),
        );
        let outcome = HOOK_TERMINAL_FOREGROUND
            .scope(false, run)
            .await
            .expect("a hook that never reads its payload must end at its timeout");
        assert_eq!(outcome, RawHookOutcome::Timeout);
    }

    /// A hook shell (the group leader) that records its PID and keeps a grandchild running.
    #[cfg(target_os = "linux")]
    struct HookTree {
        _dir: tempfile::TempDir,
        command: String,
        leader: PathBuf,
        grandchild: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl HookTree {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (leader, grandchild) = (dir.path().join("pid"), dir.path().join("gpid"));
            let command = format!(
                "echo $$ > '{}'; sleep 30 & echo $! > '{}'; wait",
                leader.display(),
                grandchild.display()
            );
            Self {
                _dir: dir,
                command,
                leader,
                grandchild,
            }
        }

        async fn pids(&self) -> (libc::pid_t, libc::pid_t) {
            (
                prompt_hook_wait_for_pid(&self.leader).await,
                prompt_hook_wait_for_pid(&self.grandchild).await,
            )
        }

        /// The leader is our child; the grandchild is adopted by this subreaper process once
        /// the leader exits, so both are checked without depending on PID 1.
        async fn assert_killed(&self, (leader, grandchild): (libc::pid_t, libc::pid_t), how: &str) {
            assert!(
                reaped_within(leader, Duration::from_secs(10)).await,
                "a {how} hook must not leave its process running"
            );
            assert_eq!(
                adopted_exit_signal(grandchild).await,
                Some(libc::SIGKILL),
                "a {how} hook must kill its grandchild"
            );
        }
    }

    /// Waits for an adopted process to exit and reaps it: the signal that killed it, or `None`
    /// if it exited on its own.
    #[cfg(target_os = "linux")]
    async fn adopted_exit_signal(pid: libc::pid_t) -> Option<libc::c_int> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut status = 0;
                match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
                    reaped if reaped == pid => {
                        break libc::WIFSIGNALED(status).then(|| libc::WTERMSIG(status));
                    }
                    // Still running, or its parent has not exited yet to hand it to us.
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("the hook's grandchild never exited")
    }

    #[cfg(target_os = "linux")]
    const SINGLE_HOOK_CASE_ENV: &str = "REFACT_TEST_SINGLE_HOOK_CASE";

    /// Runs `case` in a child test process that is a child subreaper, so the hook's orphaned
    /// members are reaped and checked there with waitpid instead of depending on PID 1.
    #[cfg(target_os = "linux")]
    async fn run_isolated_single_hook_case(case: &str) {
        let fixture = tempfile::tempdir().unwrap();
        let selector = format!(
            "{}::single_hook_isolated_case",
            module_path!().split_once("::").unwrap().1
        );
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .kill_on_drop(true)
            .current_dir(fixture.path())
            .env(SINGLE_HOOK_CASE_ENV, case)
            .args(["--ignored", "--exact", &selector, "--nocapture"]);
        let output = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success() && fixture.path().join("proved").exists(),
            "{case}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "isolates the single-hook oracle's process-wide subreaper flag"]
    async fn single_hook_isolated_case() {
        // Runs only inside run_isolated_single_hook_case's child process.
        let Ok(case) = std::env::var(SINGLE_HOOK_CASE_ENV) else {
            return;
        };
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        HOOK_TERMINAL_FOREGROUND
            .scope(false, single_hook_case(&case))
            .await;
        fs::write("proved", b"ok").unwrap();
    }

    #[cfg(target_os = "linux")]
    async fn single_hook_case(case: &str) {
        let tree = HookTree::new();
        match case {
            "dropped" => {
                let (config, payload, limits) = single_hook(&tree.command, 60);
                let mut run = Box::pin(run_single_hook(&config, &payload, &limits, None));
                let pids = tokio::select! {
                    outcome = &mut run => panic!("the hook must still be running: {outcome:?}"),
                    pids = tree.pids() => pids,
                };
                drop(run);
                tree.assert_killed(pids, "dropped").await;
            }
            "timed-out" => {
                let (config, payload, limits) = single_hook(&tree.command, 3);
                let mut run = Box::pin(run_single_hook(&config, &payload, &limits, None));
                // The tree must be up before the deadline can matter.
                let pids = tokio::select! {
                    outcome = &mut run => panic!("the hook ended before its tree started: {outcome:?}"),
                    pids = tree.pids() => pids,
                };
                assert_eq!(run.await, RawHookOutcome::Timeout);
                tree.assert_killed(pids, "timed-out").await;
            }
            "shut-down" => {
                let (config, payload, limits) = single_hook(&tree.command, 60);
                let shutdown = CancellationToken::new();
                let mut run =
                    Box::pin(run_single_hook(&config, &payload, &limits, Some(&shutdown)));
                let pids = tokio::select! {
                    outcome = &mut run => panic!("the hook must still be running: {outcome:?}"),
                    pids = tree.pids() => pids,
                };
                shutdown.cancel();
                assert_eq!(run.await, RawHookOutcome::Cancelled);
                tree.assert_killed(pids, "shut-down").await;
            }
            "held-output" => {
                // A complete deny before exit, but a background child still holds stdout.
                let command = format!(
                    "echo '{{\"decision\":\"block\",\"reason\":\"held\"}}'; sleep 30 & echo $! > '{}'; exit 0",
                    tree.grandchild.display()
                );
                let (config, payload, limits) = single_hook(&command, 2);
                let hook = ControlHook::new(config).unwrap();
                let outcome = tokio::time::timeout(
                    Duration::from_secs(7),
                    hook.evaluate(&payload, &limits, None),
                )
                .await
                .expect("a hook whose child holds its output must end at its timeout");
                assert_eq!(outcome, ControlOutcome::Timeout);
                assert!(matches!(
                    resolve_control_verdict(&[outcome]),
                    ControlVerdict::Deny(_)
                ));
                let grandchild = prompt_hook_wait_for_pid(&tree.grandchild).await;
                assert_eq!(adopted_exit_signal(grandchild).await, Some(libc::SIGKILL));
            }
            other => panic!("unknown single-hook case {other}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropped_single_hook_kills_its_leader_and_grandchild() {
        run_isolated_single_hook_case("dropped").await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timed_out_single_hook_kills_its_leader_and_grandchild() {
        run_isolated_single_hook_case("timed-out").await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shut_down_single_hook_kills_its_leader_and_grandchild() {
        run_isolated_single_hook_case("shut-down").await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn control_hook_whose_child_holds_its_output_denies_at_its_timeout() {
        run_isolated_single_hook_case("held-output").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_hook_whose_verdict_is_cut_off_at_its_timeout_denies() {
        // Exit 0 with half a deny; a background child holds stdout and writes the rest only
        // after the deadline, which would otherwise read as an allow.
        let command =
            r#"printf '{"decision":"deny",'; (sleep 4; printf '"reason":"late"}') & exit 0"#;
        let (config, payload, limits) = single_hook(command, 2);
        let hook = ControlHook::new(config).unwrap();
        let evaluate = tokio::time::timeout(
            Duration::from_secs(10),
            hook.evaluate(&payload, &limits, None),
        );
        let outcome = HOOK_TERMINAL_FOREGROUND
            .scope(false, evaluate)
            .await
            .expect("a hook whose output is held must end at its timeout");
        assert_eq!(outcome, ControlOutcome::Timeout);
        assert!(matches!(
            resolve_control_verdict(&[outcome]),
            ControlVerdict::Deny(_)
        ));
    }

    /// Whether `pid` has exited (a zombie, or already reaped), without waiting on it.
    #[cfg(target_os = "linux")]
    async fn exited_within(pid: libc::pid_t, limit: Duration) -> bool {
        let exited = || match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z')),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        tokio::time::timeout(limit, async {
            while !exited() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    /// Runs a control hook that prints a complete allow, then exits while a child holds its
    /// output until released. Its drain pauses until both the output's EOF and shutdown (or,
    /// without shutdown, the deadline) are ready, and only then looks at them.
    #[cfg(target_os = "linux")]
    async fn drain_with_eof_and(shut_down: bool) -> ControlOutcome {
        let dir = tempfile::tempdir().unwrap();
        let (holder, release) = (dir.path().join("holder"), dir.path().join("release"));
        let command = format!(
            "printf '{{\"decision\":\"allow\"}}'; \
             sh -c 'echo $$ > {}; while [ ! -f {} ]; do sleep 0.01; done' & exit 0",
            holder.display(),
            release.display()
        );
        let (config, payload, limits) = single_hook(&command, if shut_down { 60 } else { 2 });
        let hook = ControlHook::new(config).unwrap();
        let shutdown = CancellationToken::new();
        let (entered, resume) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let evaluate = hook.evaluate(&payload, &limits, Some(&shutdown));
        let evaluate = HOOK_DRAIN_ENTERED.scope(entered.clone(), evaluate);
        let evaluate = HOOK_DRAIN_RESUME.scope(resume.clone(), evaluate);
        let mut evaluate = Box::pin(HOOK_TERMINAL_FOREGROUND.scope(false, evaluate));
        tokio::select! {
            outcome = &mut evaluate => panic!("the hook's output is still held: {outcome:?}"),
            _ = entered.notified() => {}
        }
        let holder = prompt_hook_wait_for_pid(&holder).await;
        if shut_down {
            shutdown.cancel();
        } else {
            // The drain began right after the start: 3 s later the 2 s deadline has passed.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        fs::write(&release, b"").unwrap();
        assert!(exited_within(holder, Duration::from_secs(10)).await);
        resume.notify_one();
        tokio::time::timeout(Duration::from_secs(10), evaluate)
            .await
            .expect("the drain must end once resumed")
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn control_hook_shut_down_as_its_output_ends_is_cancelled() {
        let outcome = drain_with_eof_and(true).await;
        assert_eq!(outcome, ControlOutcome::Cancelled);
        assert!(matches!(
            resolve_control_verdict(&[outcome]),
            ControlVerdict::Deny(_)
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn control_hook_past_its_deadline_as_its_output_ends_times_out() {
        let outcome = drain_with_eof_and(false).await;
        assert_eq!(outcome, ControlOutcome::Timeout);
        assert!(matches!(
            resolve_control_verdict(&[outcome]),
            ControlVerdict::Deny(_)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_hook_shut_down_while_its_output_drains_is_cancelled() {
        // A complete allow, but a background child still holds stdout when shutdown comes.
        let command = r#"printf '{"decision":"allow"}'; sleep 30 & exit 0"#;
        let (config, payload, limits) = single_hook(command, 60);
        let hook = ControlHook::new(config).unwrap();
        let shutdown = CancellationToken::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let evaluate = HOOK_DRAIN_ENTERED.scope(
            entered.clone(),
            hook.evaluate(&payload, &limits, Some(&shutdown)),
        );
        let mut evaluate = Box::pin(HOOK_TERMINAL_FOREGROUND.scope(false, evaluate));
        tokio::select! {
            outcome = &mut evaluate => panic!("the hook's output is still held: {outcome:?}"),
            _ = entered.notified() => {}
        }
        shutdown.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(10), evaluate)
            .await
            .expect("shutdown must end the drain");
        assert_eq!(outcome, ControlOutcome::Cancelled);
        assert!(matches!(
            resolve_control_verdict(&[outcome]),
            ControlVerdict::Deny(_)
        ));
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
