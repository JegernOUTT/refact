use crate::buddy::slot::BuddySlotExt;
use std::sync::Arc;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tracing::info;
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use super::actor::redact_sensitive;
use super::diagnostics::DiagnosticContext;
use super::types::BuddyActivity;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum};
use crate::tools::tools_description::Tool;

fn extract_tool_text(out: Vec<ContextEnum>, fallback: &str) -> String {
    out.into_iter()
        .find_map(|item| match item {
            ContextEnum::ChatMessage(msg) => match msg.content {
                ChatContent::SimpleText(text) => Some(text),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| fallback.to_string())
}

const RATE_LIMIT_SECS: u64 = 3600;
const DEDUP_SECS: i64 = 86400;
const TRUSTED_COMMAND_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";

fn trusted_issue_binary(binary: &str) -> PathBuf {
    for dir in TRUSTED_COMMAND_PATH.split(':') {
        let path = Path::new(dir).join(binary);
        if path.is_file() {
            return path;
        }
    }
    PathBuf::from(binary)
}

#[derive(Debug)]
pub struct IssueGate {
    pub has_issue_text: bool,
    pub has_repro_context: bool,
    pub integration_configured: bool,
    pub auto_creation_enabled: bool,
    pub within_rate_limit: bool,
}

pub fn check_issue_gate(gate: &IssueGate) -> bool {
    gate.has_issue_text
        && gate.has_repro_context
        && gate.integration_configured
        && gate.auto_creation_enabled
        && gate.within_rate_limit
}

pub fn check_manual_issue_gate(gate: &IssueGate) -> bool {
    gate.has_issue_text && gate.integration_configured
}

fn gate_error(gate: &IssueGate, manual: bool) -> String {
    if !gate.has_issue_text {
        return "gate blocked: no issue text (need non-empty error or issue title/body)"
            .to_string();
    }
    if !manual && !gate.has_repro_context {
        return "gate blocked: no reproduction context (source file or tool name required)"
            .to_string();
    }
    if !gate.integration_configured {
        return "gate blocked: no issue tracker integration configured".to_string();
    }
    if !manual && !gate.auto_creation_enabled {
        return "gate blocked: automatic issue creation is disabled in settings".to_string();
    }
    if !manual && !gate.within_rate_limit {
        return "gate blocked: rate limit active (one issue per hour)".to_string();
    }
    "gate blocked: unknown condition".to_string()
}

#[derive(Clone)]
pub(crate) enum IssueProvider {
    GitHub { binary: String, token: String },
    GitLab { binary: String, token: String },
}

impl std::fmt::Debug for IssueProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IssueProvider::GitHub {
                binary, ..
            } => f
                .debug_struct("GitHub")
                .field("binary", binary)
                .field("token", &"[REDACTED]")
                .finish(),
            IssueProvider::GitLab {
                binary, ..
            } => f
                .debug_struct("GitLab")
                .field("binary", binary)
                .field("token", &"[REDACTED]")
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RepoHost {
    GitHub,
    GitLab,
    GitLabSelfHosted(String),
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoInfo {
    pub owner: String,
    pub repo: String,
    pub host: RepoHost,
}

impl RepoInfo {
    fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

pub struct BuddyIssueCreateResult {
    pub url: String,
    pub provider: String,
    pub repo: String,
}

pub(crate) fn validate_issue_binary(configured: &str) -> Result<&'static str, String> {
    if configured.contains('/') || configured.contains('\\') {
        return Err(format!(
            "issue binary must be bare command, got path: {}",
            configured
        ));
    }
    match configured {
        "gh" => Ok("gh"),
        "glab" => Ok("glab"),
        other => Err(format!("unsupported issue binary: {}", other)),
    }
}

async fn try_read_github(config_dir: &PathBuf) -> Result<Option<IssueProvider>, String> {
    let path = config_dir.join("integrations.d").join("github.yaml");
    let content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let val: serde_yaml::Value = match serde_yaml::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let token = match val.get("gh_token").and_then(|v| v.as_str()) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => return Ok(None),
    };
    let configured = val
        .get("gh_binary_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("gh");
    let binary = validate_issue_binary(configured)?.to_string();
    Ok(Some(IssueProvider::GitHub {
        binary,
        token,
    }))
}

async fn try_read_gitlab(config_dir: &PathBuf) -> Result<Option<IssueProvider>, String> {
    let path = config_dir.join("integrations.d").join("gitlab.yaml");
    let content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let val: serde_yaml::Value = match serde_yaml::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let token = match val.get("glab_token").and_then(|v| v.as_str()) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => return Ok(None),
    };
    let configured = val
        .get("glab_binary_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("glab");
    let binary = validate_issue_binary(configured)?.to_string();
    Ok(Some(IssueProvider::GitLab {
        binary,
        token,
    }))
}

pub(crate) fn parse_remote_url(url: &str) -> Option<RepoInfo> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        return parse_remote_path(host, path);
    }

    if let Ok(parsed) = url::Url::parse(trimmed) {
        let host = parsed.host_str()?;
        let path = parsed.path().trim_start_matches('/');
        return parse_remote_path(host, path);
    }

    None
}

fn parse_remote_path(host: &str, path: &str) -> Option<RepoInfo> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let mut repo = parts[parts.len() - 1].to_string();
    if repo.ends_with(".git") {
        repo.truncate(repo.len() - 4);
    }
    let normalized_host = host.to_ascii_lowercase();
    let host = match normalized_host.as_str() {
        "github.com" => RepoHost::GitHub,
        "gitlab.com" => RepoHost::GitLab,
        _ if normalized_host.split('.').any(|label| label == "gitlab") => {
            RepoHost::GitLabSelfHosted(normalized_host)
        }
        _ => RepoHost::Unsupported(normalized_host),
    };
    let owner = match &host {
        RepoHost::GitHub => parts[parts.len() - 2].to_string(),
        RepoHost::GitLab | RepoHost::GitLabSelfHosted(_) | RepoHost::Unsupported(_) => {
            parts[..parts.len() - 1].join("/")
        }
    };
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(RepoInfo {
        owner,
        repo,
        host,
    })
}

fn repo_host_provider(repo: &RepoInfo) -> Result<&'static str, String> {
    match &repo.host {
        RepoHost::GitHub => Ok("github"),
        RepoHost::GitLab | RepoHost::GitLabSelfHosted(_) => Ok("gitlab"),
        RepoHost::Unsupported(host) => Err(format!("unsupported issue repository host: {host}")),
    }
}

pub(crate) async fn detect_repo_from_git(project_root: &Path) -> Option<RepoInfo> {
    let output = Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["remote", "get-url", "origin"])
        .env("PATH", TRUSTED_COMMAND_PATH)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    parse_remote_url(&url)
}

async fn detect_provider(
    gcx: AppState,
    repo: &RepoInfo,
    preferred_provider: Option<&str>,
) -> Result<Option<IssueProvider>, String> {
    let active = crate::files_correction::get_active_project_path(gcx.gcx.clone()).await;
    let (config_dirs, global_config_dir) =
        crate::wiring::integrations::config::get_config_dirs(gcx.gcx.clone(), &active)
            .await;
    let mut search_dirs: Vec<PathBuf> = config_dirs;
    search_dirs.push(global_config_dir);

    let mut gh_provider: Option<IssueProvider> = None;
    let mut gl_provider: Option<IssueProvider> = None;

    for dir in &search_dirs {
        if gh_provider.is_none() {
            gh_provider = try_read_github(dir).await?;
        }
        if gl_provider.is_none() {
            gl_provider = try_read_gitlab(dir).await?;
        }
    }

    let host_provider = repo_host_provider(repo)?;
    Ok(match preferred_provider {
        Some("github") if host_provider == "github" => gh_provider,
        Some("gitlab") if host_provider == "gitlab" => gl_provider,
        Some(requested) => {
            return Err(format!(
                "requested provider '{requested}' does not match the detected repository host '{host_provider}'"
            ));
        }
        _ if host_provider == "github" => gh_provider,
        _ => gl_provider,
    })
}

async fn github_mcp_issue_tool(gcx: AppState) -> Option<String> {
    let groups = crate::tools::tools_list::get_integration_tools(gcx.gcx.clone()).await;
    groups
        .into_iter()
        .flat_map(|group| group.tools)
        .find_map(|tool| {
            let desc = tool.tool_description();
            let name = desc.name;
            let cfg = desc.source.config_path;
            let is_github = name.contains("github") || cfg.contains("github");
            if is_github && name.ends_with("_create_issue") {
                Some(name)
            } else {
                None
            }
        })
}

pub async fn has_github_mcp(gcx: AppState) -> bool {
    github_mcp_issue_tool(gcx).await.is_some()
}

pub async fn investigation_logs(
    gcx: AppState,
    error: &str,
    collected_at: Option<&str>,
) -> Result<String, String> {
    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            gcx.clone(),
            4000,
            20,
            false,
            vec![ChatMessage::new("user".to_string(), error.to_string())],
            String::new(),
            None,
            String::new(),
            None,
            None,
        )
        .await,
    ));
    let mut tool = crate::tools::tool_buddy_get_logs::ToolBuddyGetLogs {
        config_path: String::new(),
    };
    let mut args = HashMap::new();
    args.insert("lines".to_string(), serde_json::json!(80));
    args.insert("errors_only".to_string(), serde_json::json!(true));
    let (_, out) = tool
        .tool_execute(ccx, &"buddy_logs".to_string(), &args)
        .await?;
    let text = extract_tool_text(out, "Investigation logs were unavailable.");
    let Some(collected_at) = collected_at else {
        return Ok(text);
    };

    let mut kept = Vec::new();
    for line in text.lines() {
        if line.starts_with("Log lines (")
            || line.trim().is_empty()
            || crate::buddy::actor::same_day_log_filter(line, collected_at)
        {
            kept.push(line.to_string());
        }
    }

    if kept.len() <= 1 {
        return Ok("No log lines found matching the diagnostic timestamp window.".to_string());
    }

    Ok(kept.join("\n"))
}

pub async fn investigation_internal_context(gcx: AppState) -> Result<String, String> {
    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            gcx.clone(),
            4000,
            20,
            false,
            vec![],
            String::new(),
            None,
            String::new(),
            None,
            None,
        )
        .await,
    ));
    let mut tool = crate::tools::tool_buddy_get_context::ToolBuddyGetContext {
        config_path: String::new(),
    };
    let mut args = HashMap::new();
    args.insert(
        "sections".to_string(),
        serde_json::json!([
            "integrations",
            "mcp_servers",
            "setup_status",
            "project_info"
        ]),
    );
    let (_, out) = tool
        .tool_execute(ccx, &"buddy_ctx".to_string(), &args)
        .await?;
    Ok(extract_tool_text(
        out,
        "Investigation context was unavailable.",
    ))
}

pub(crate) fn mcp_issue_args(
    owner: &str,
    repo: &str,
    title: &str,
    body: &str,
    labels: Vec<String>,
) -> serde_json::Value {
    serde_json::json!({
        "owner": owner,
        "repo": repo,
        "title": title,
        "body": body,
        "labels": labels,
    })
}

pub async fn create_issue_via_mcp(
    gcx: AppState,
    context: &DiagnosticContext,
    title: &str,
    body: &str,
    labels: Vec<String>,
    manual: bool,
) -> Result<BuddyIssueCreateResult, String> {
    let project_root = crate::files_correction::get_project_dirs(gcx.gcx.clone())
        .await
        .into_iter()
        .next()
        .ok_or_else(|| "no project root".to_string())?;
    let repo = detect_repo_from_git(&project_root)
        .await
        .ok_or_else(|| "could not detect issue repository from git origin remote".to_string())?;
    if !matches!(&repo.host, RepoHost::GitHub) {
        return Err("GitHub MCP issue creation requires a GitHub origin remote".to_string());
    }

    let mcp_tool = github_mcp_issue_tool(gcx.clone())
        .await
        .ok_or_else(|| "GitHub MCP issue tool not available".to_string())?;
    let (auto_enabled, last_issue_at, recent_errors) = issue_control_snapshot(gcx.clone()).await?;
    let prepared = prepare_issue_content(
        context,
        Some(title),
        Some(body),
        true,
        auto_enabled,
        manual,
        last_issue_at,
        &recent_errors,
    )?;

    let mut ccx_inner = AtCommandsContext::new_from_app(
        gcx.clone(),
        4000,
        20,
        false,
        vec![],
        String::new(),
        None,
        String::new(),
        None,
        None,
    )
    .await;
    ccx_inner.tool_access_bypass = true;
    let ccx = Arc::new(AMutex::new(ccx_inner));
    let mut tool = crate::tools::tool_mcp_call::ToolMcpCall {};
    let mut args = HashMap::new();
    args.insert("tool_name".to_string(), serde_json::json!(mcp_tool));
    args.insert(
        "args".to_string(),
        mcp_issue_args(
            &repo.owner,
            &repo.repo,
            &prepared.title,
            &prepared.body,
            labels,
        ),
    );
    let (_, out) = tool
        .tool_execute(ccx, &"buddy_mcp_issue".to_string(), &args)
        .await?;
    let text = extract_tool_text(out, "");
    let activity = BuddyActivity {
        icon: "🐛".to_string(),
        title: "Issue created".to_string(),
        description: format!("Auto-created issue: {}", text),
        timestamp: chrono::Utc::now().to_rfc3339(),
        activity_type: "issue_created".to_string(),
        chat_id: None,
        failure_category: None,
        failure_summary: None,
    };
    record_issue_success(gcx, prepared.dedupe_text, activity).await;

    Ok(BuddyIssueCreateResult {
        url: text,
        provider: "github_mcp".to_string(),
        repo: repo.full_name(),
    })
}

pub async fn resolve_issue_context(
    gcx: AppState,
    diagnostic_index: Option<usize>,
    diagnostic_id: Option<String>,
    collected_at: Option<String>,
    error: Option<String>,
) -> Result<DiagnosticContext, String> {
    let pre_diag =
        if diagnostic_index.is_none() && diagnostic_id.is_none() && collected_at.is_none() {
            match error.as_ref() {
                Some(err) => {
                    Some(crate::buddy::diagnostics::collect_diagnostics(gcx.clone(), err).await)
                }
                None => None,
            }
        } else {
            None
        };

    crate::buddy::actor::resolve_diagnostic(
        gcx,
        diagnostic_index,
        diagnostic_id.as_deref(),
        collected_at.as_deref(),
        pre_diag,
    )
    .await
}

async fn issue_control_snapshot(
    gcx: AppState,
) -> Result<
    (
        bool,
        Option<std::time::Instant>,
        Vec<(String, chrono::DateTime<chrono::Utc>)>,
    ),
    String,
> {
    let buddy_arc = gcx.buddy.buddy.service().clone();
    let lock = buddy_arc.lock().await;
    let svc = lock
        .as_ref()
        .ok_or_else(|| "buddy service not initialized".to_string())?;

    Ok((
        svc.settings.auto_issue_creation,
        svc.last_issue_at,
        svc.recent_issue_errors.clone(),
    ))
}

/// Resolve a stored diagnostic by reference, or synthesize a `DiagnosticContext` from an
/// agent-supplied finding. A diagnostic reference (`diagnostic_index`/`diagnostic_id`/
/// `collected_at`) takes precedence. Otherwise the finding must carry an `error` and/or a
/// `source_file`/`tool_name` so the synthesized context can satisfy the reproduction-context
/// gate; `title`/`body` are used as the message fallback when no `error` is given.
pub async fn resolve_or_synthesize_context(
    gcx: AppState,
    diagnostic_index: Option<usize>,
    diagnostic_id: Option<String>,
    collected_at: Option<String>,
    error: Option<String>,
    source_file: Option<String>,
    tool_name: Option<String>,
    title: &str,
    body: &str,
) -> Result<DiagnosticContext, String> {
    if diagnostic_index.is_some() || diagnostic_id.is_some() || collected_at.is_some() {
        return resolve_issue_context(gcx, diagnostic_index, diagnostic_id, collected_at, error)
            .await;
    }

    let has_error = error
        .as_deref()
        .map(|e| !e.trim().is_empty())
        .unwrap_or(false);
    if !has_error && source_file.is_none() && tool_name.is_none() {
        return Err(
            "provide a diagnostic reference (diagnostic_id, diagnostic_index, or collected_at), \
             OR reproduction context (source_file or tool_name) together with either an `error` \
             or the issue title/body"
                .to_string(),
        );
    }

    let message = match error {
        Some(err) if !err.trim().is_empty() => err,
        _ => format!("{title}\n\n{body}"),
    };
    let mut ctx = crate::buddy::diagnostics::collect_diagnostics_from_error(&message);
    ctx.source_file = source_file;
    ctx.tool_name = tool_name;
    Ok(ctx)
}

/// File a confirmed agent issue from a resolved/synthesized context, preferring GitHub MCP
/// and falling back to the native gh/glab path. The standard integration, auto-creation,
/// rate-limit, dedup, and redaction gates still apply.
pub async fn create_confirmed_issue(
    gcx: AppState,
    context: &DiagnosticContext,
    title: &str,
    body: &str,
    labels: Vec<String>,
) -> Result<BuddyIssueCreateResult, String> {
    create_confirmed_issue_with_provider(gcx, context, title, body, labels, None).await
}

pub async fn create_confirmed_issue_with_provider(
    gcx: AppState,
    context: &DiagnosticContext,
    title: &str,
    body: &str,
    labels: Vec<String>,
    provider: Option<String>,
) -> Result<BuddyIssueCreateResult, String> {
    let provider = provider.as_deref();
    // Detect the repo once; validate any explicit provider override against the actual host so a
    // mismatched override cannot file to the wrong backend or mislabel the result.
    let project_root = crate::files_correction::get_project_dirs(gcx.gcx.clone())
        .await
        .into_iter()
        .next()
        .ok_or_else(|| "no project root".to_string())?;
    let repo = detect_repo_from_git(&project_root)
        .await
        .ok_or_else(|| "could not detect issue repository from git origin remote".to_string())?;
    let host_provider = repo_host_provider(&repo)?;
    if let Some(requested) = provider {
        if requested != host_provider {
            return Err(format!(
                "requested provider '{requested}' does not match the detected repository host '{host_provider}'"
            ));
        }
    }

    // Only take the GitHub MCP path when the repo is actually GitHub; GitLab/self-hosted repos
    // fall through to the native glab path.
    if matches!(repo.host, RepoHost::GitHub) && has_github_mcp(gcx.clone()).await {
        return create_issue_via_mcp(gcx, context, title, body, labels, false).await;
    }

    let (auto_enabled, last_issue_at, recent_errors) = issue_control_snapshot(gcx.clone()).await?;
    let (url, _activity) = create_issue_with_options(
        gcx.clone(),
        context,
        Some(title),
        Some(body),
        labels,
        provider,
        auto_enabled,
        false,
        last_issue_at,
        &recent_errors,
    )
    .await?;

    Ok(BuddyIssueCreateResult {
        url,
        provider: host_provider.to_string(),
        repo: repo.full_name(),
    })
}

pub(crate) fn redact_diagnostic_text(text: &str) -> String {
    let mut result = redact_sensitive(text);
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            result = result.replace(&home, "~");
        }
    }
    if result.chars().count() > 2000 {
        result = result.chars().take(2000).collect();
    }
    result
}

pub(crate) fn sanitize_title(raw: &str) -> String {
    let single: String = raw.chars().filter(|&c| c != '\n' && c != '\r').collect();
    if single.chars().count() > 120 {
        single.chars().take(120).collect()
    } else {
        single
    }
}

pub(crate) fn sanitize_body(raw: &str) -> String {
    let escaped = raw.replace("```", "'''");
    if escaped.chars().count() > 4000 {
        escaped.chars().take(4000).collect()
    } else {
        escaped
    }
}

fn format_issue_body(ctx: &DiagnosticContext) -> String {
    let mut body = format!(
        "**Error type**: {}\n**Severity**: {:?}\n**Collected at**: {}\n\n**Message**:\n```\n{}\n```",
        ctx.error_type, ctx.severity, ctx.collected_at, ctx.error_message
    );
    if let Some(ref file) = ctx.source_file {
        body.push_str(&format!("\n\n**Source file**: `{}`", file));
    }
    if let Some(ref tool) = ctx.tool_name {
        body.push_str(&format!("\n**Tool**: `{}`", tool));
    }
    if let Some(ref chat) = ctx.chat_id {
        body.push_str(&format!("\n**Chat ID**: `{}`", chat));
    }
    body.push_str("\n\n_Auto-created by companion diagnostics pipeline._");
    body
}

pub(crate) fn issue_title_and_body(ctx: &DiagnosticContext) -> (String, String) {
    let mut redacted = ctx.clone();
    redacted.error_message = redact_diagnostic_text(&ctx.error_message);
    let raw_title = format!(
        "[Companion] {}: {}",
        ctx.error_type,
        &redacted.error_message.chars().take(80).collect::<String>()
    );
    let title = sanitize_title(&raw_title);
    let raw_body = format_issue_body(&redacted);
    let body = sanitize_body(&raw_body);
    (title, body)
}

fn redact_issue_text(text: &str) -> String {
    let mut result = redact_sensitive(text);
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            result = result.replace(&home, "~");
        }
    }
    result
}

pub fn sanitize_issue_title(raw: &str) -> String {
    sanitize_title(&redact_issue_text(raw))
}

pub fn sanitize_issue_body(raw: &str) -> String {
    sanitize_body(&redact_issue_text(raw))
}

pub fn sanitize_labels(raw: &[String]) -> Vec<String> {
    raw.iter()
        .map(|label| redact_sensitive(label))
        .map(|label| label.chars().take(50).collect::<String>())
        .filter(|label| !label.trim().is_empty())
        .take(5)
        .collect()
}

fn native_issue_args(
    repo_name: &str,
    title: &str,
    body: &str,
    labels: &[String],
    github: bool,
) -> Vec<String> {
    let mut args = if github {
        vec![
            "issue".to_string(),
            "create".to_string(),
            "-R".to_string(),
            repo_name.to_string(),
            "--title".to_string(),
            title.to_string(),
            "--body".to_string(),
            body.to_string(),
        ]
    } else {
        vec![
            "issue".to_string(),
            "create".to_string(),
            "-R".to_string(),
            repo_name.to_string(),
            "--title".to_string(),
            title.to_string(),
            "--description".to_string(),
            body.to_string(),
        ]
    };
    for label in labels {
        args.push("--label".to_string());
        args.push(label.clone());
    }
    args
}

pub(crate) fn issue_dedupe_text(context: &DiagnosticContext) -> String {
    redact_diagnostic_text(&context.error_message)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedIssue {
    pub title: String,
    pub body: String,
    pub dedupe_text: String,
}

pub(crate) fn prepare_issue_content(
    context: &DiagnosticContext,
    raw_title: Option<&str>,
    raw_body: Option<&str>,
    integration_configured: bool,
    auto_creation_enabled: bool,
    manual: bool,
    last_issue_at: Option<std::time::Instant>,
    recent_errors: &[(String, chrono::DateTime<chrono::Utc>)],
) -> Result<PreparedIssue, String> {
    let gate = IssueGate {
        has_issue_text: !context.error_message.trim().is_empty()
            || raw_title.map(|t| !t.trim().is_empty()).unwrap_or(false)
            || raw_body.map(|b| !b.trim().is_empty()).unwrap_or(false),
        has_repro_context: context.source_file.is_some() || context.tool_name.is_some(),
        integration_configured,
        auto_creation_enabled,
        within_rate_limit: last_issue_at
            .map(|t| t.elapsed().as_secs() >= RATE_LIMIT_SECS)
            .unwrap_or(true),
    };

    let passed = if manual {
        check_manual_issue_gate(&gate)
    } else {
        check_issue_gate(&gate)
    };

    if !passed {
        return Err(gate_error(&gate, manual));
    }

    let dedupe_text = issue_dedupe_text(context);
    let now = chrono::Utc::now();
    for (msg, ts) in recent_errors {
        let age = now.signed_duration_since(*ts).num_seconds();
        if age < DEDUP_SECS && (msg == &dedupe_text || msg == &context.error_message) {
            return Err("Duplicate issue suppressed (same error within 24h)".to_string());
        }
    }

    let (title, body) = match (raw_title, raw_body) {
        (Some(title), Some(body)) => (sanitize_issue_title(title), sanitize_issue_body(body)),
        _ => issue_title_and_body(context),
    };

    if title.trim().is_empty() {
        return Err("issue title empty after sanitization".to_string());
    }
    if body.trim().is_empty() {
        return Err("issue body empty after sanitization".to_string());
    }

    Ok(PreparedIssue {
        title,
        body,
        dedupe_text,
    })
}

pub(crate) async fn record_issue_success(
    gcx: AppState,
    dedupe_text: String,
    activity: BuddyActivity,
) {
    let buddy_arc = gcx.buddy.buddy.service().clone();
    let mut lock = buddy_arc.lock().await;
    if let Some(svc) = lock.as_mut() {
        svc.record_issue_created(dedupe_text);
        svc.add_activity(activity);
    }
}

pub async fn create_issue(
    gcx: AppState,
    context: &DiagnosticContext,
    raw_title: Option<&str>,
    raw_body: Option<&str>,
    auto_creation_enabled: bool,
    manual: bool,
    last_issue_at: Option<std::time::Instant>,
    recent_errors: &[(String, chrono::DateTime<chrono::Utc>)],
) -> Result<(String, BuddyActivity), String> {
    create_issue_with_options(
        gcx,
        context,
        raw_title,
        raw_body,
        Vec::new(),
        None,
        auto_creation_enabled,
        manual,
        last_issue_at,
        recent_errors,
    )
    .await
}

async fn create_issue_with_options(
    gcx: AppState,
    context: &DiagnosticContext,
    raw_title: Option<&str>,
    raw_body: Option<&str>,
    labels: Vec<String>,
    preferred_provider: Option<&str>,
    auto_creation_enabled: bool,
    manual: bool,
    last_issue_at: Option<std::time::Instant>,
    recent_errors: &[(String, chrono::DateTime<chrono::Utc>)],
) -> Result<(String, BuddyActivity), String> {
    let project_root = crate::files_correction::get_project_dirs(gcx.gcx.clone())
        .await
        .into_iter()
        .next()
        .ok_or_else(|| "no project root".to_string())?;

    let repo = detect_repo_from_git(&project_root)
        .await
        .ok_or_else(|| "could not detect issue repository from git origin remote".to_string())?;
    let provider = detect_provider(gcx.clone(), &repo, preferred_provider).await?;

    let prepared = prepare_issue_content(
        context,
        raw_title,
        raw_body,
        provider.is_some(),
        auto_creation_enabled,
        manual,
        last_issue_at,
        recent_errors,
    )?;
    let provider = provider
        .ok_or_else(|| "gate blocked: no issue tracker integration configured".to_string())?;

    let url = run_issue_create(
        provider,
        &repo,
        &project_root,
        &prepared.title,
        &prepared.body,
        &labels,
    )
    .await?;

    info!("buddy: created issue {}", url);

    let activity = BuddyActivity {
        icon: "🐛".to_string(),
        title: "Issue created".to_string(),
        description: format!("Auto-created issue: {}", url),
        timestamp: chrono::Utc::now().to_rfc3339(),
        activity_type: "issue_created".to_string(),
        chat_id: None,
        failure_category: None,
        failure_summary: None,
    };
    record_issue_success(gcx, prepared.dedupe_text, activity.clone()).await;
    Ok((url, activity))
}

async fn run_issue_create(
    provider: IssueProvider,
    repo: &RepoInfo,
    project_root: &Path,
    title: &str,
    body: &str,
    labels: &[String],
) -> Result<String, String> {
    let repo_name = repo.full_name();
    match provider {
        IssueProvider::GitHub {
            binary,
            token,
        } => {
            let args = native_issue_args(&repo_name, title, body, labels, true);
            let out = Command::new(trusted_issue_binary(&binary))
                .args(&args)
                .current_dir(project_root)
                .env("PATH", TRUSTED_COMMAND_PATH)
                .env("GH_TOKEN", &token)
                .env("GITHUB_TOKEN", &token)
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .map_err(|e| format!("gh failed: {}", e))?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        }
        IssueProvider::GitLab {
            binary,
            token,
        } => {
            let args = native_issue_args(&repo_name, title, body, labels, false);
            let out = Command::new(trusted_issue_binary(&binary))
                .args(&args)
                .current_dir(project_root)
                .env("PATH", TRUSTED_COMMAND_PATH)
                .env("GITLAB_TOKEN", &token)
                .stdin(std::process::Stdio::null())
                .output()
                .await
                .map_err(|e| format!("glab failed: {}", e))?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        }
    }
}
