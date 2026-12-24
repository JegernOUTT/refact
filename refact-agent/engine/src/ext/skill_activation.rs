//! Runtime activation: pack metadata can narrow tools, never grant approvals or routing.
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

pub(crate) use refact_chat_api::skill_notice::is_skill_update;
use refact_chat_api::{skill_notice, ActiveSkill, SkillActivationOrigin as Origin};
use sha2::{Digest, Sha256};

use crate::call_validation::ChatMessage;
use crate::ext::skills::{
    builtin::{self, BuiltinSkillKind},
    resolve_skill, resolve_skill_candidates, resolve_skill_name, validate_available_skill_id,
    CommandSource, ResolvedSkill, SkillFull, SkillRoots, EDITOR_NAMESPACE,
};

use super::lent_skills::{self, is_lent, LentTool};
use super::skill_load_diagnostics::{self as diagnostics, Binding, Rejection};
use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use crate::ext::config_dirs::{
    get_chat_skill_roots, get_chat_skill_roots_for_projects, skill_project_dirs,
};
use crate::worktrees::scope::ExecutionScope;
use crate::wiring::integrations::mcp_skills::{self, RemoteSkill};
use std::sync::Arc;
use tokio::sync::Mutex;

pub const MAX_ACTIVE_SKILLS: usize = 8;
const MAX_ARGUMENT_BYTES: usize = 8192;
const MAX_INSTRUCTION_BYTES: usize = 96 * 1024;

#[derive(Debug, Clone)]
pub struct Activation {
    pub pin: ActiveSkill,
    pub companion_dir: Option<PathBuf>,
    pub(crate) raw_sha256: [u8; 32],
    pub(crate) retain_after_update_in_run: Option<u64>,
    pub remote: Option<RemoteSkill>,
    pub instructions: String,
    pub settings: SkillSettings,
    pub(crate) temporary_snapshot: Option<uuid::Uuid>,
    pub(crate) temporary_lifetime: Option<tokio_util::sync::CancellationToken>,
    pub(crate) lent: bool,
    pub base_dir: Option<PathBuf>,
    pub context_paths: Vec<PathBuf>,
    pub fork_agent: Option<String>,
    pub background: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SkillSettings {
    allowed: Vec<String>,
    denied: Vec<String>,
    pub requested_model: Option<String>,
    pub requested_effort: Option<String>,
}

impl SkillSettings {
    fn of(skill: &SkillFull) -> Self {
        let canonical = |names: &[String]| {
            names
                .iter()
                .map(|name| crate::agents::tool_authority::canonical(name))
                .collect()
        };
        let denied = canonical(&skill.disallowed_tools);
        if is_lent(&skill.index.source) {
            // Its `allowed-tools` are tools of another agent and of the editor, which have other
            // names here. As a limit they would take every tool from the chat.
            return Self {
                denied,
                ..Default::default()
            };
        }
        Self {
            allowed: canonical(&skill.allowed_tools),
            denied,
            requested_model: skill.model_override().map(str::to_owned),
            requested_effort: requested_effort(skill).map(str::to_owned),
        }
    }

    pub fn allows(&self, name: &str) -> bool {
        if self.allowed.is_empty() && self.denied.is_empty() {
            return true;
        }
        let canonical = crate::agents::tool_authority::canonical(name);
        let matches = |entry: &String| *entry == canonical;
        (self.allowed.is_empty() || self.allowed.iter().any(matches))
            && !self.denied.iter().any(matches)
    }
}

fn metadata_strings<'a>(skill: &'a SkillFull, key: &str) -> Vec<&'a str> {
    match skill.frontmatter.get(key) {
        Some(serde_yaml::Value::String(s)) if key == "arguments" => {
            s.split_whitespace().take(32).collect()
        }
        Some(serde_yaml::Value::String(s)) => s.split(',').map(str::trim).take(32).collect(),
        Some(serde_yaml::Value::Sequence(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .take(32)
            .collect(),
        _ => vec![],
    }
}

pub(crate) fn matches_path(skill: &SkillFull, relative: &Path) -> bool {
    !relative.is_absolute()
        && metadata_strings(skill, "paths").into_iter().any(|pattern| {
            if pattern.is_empty()
                || pattern.len() > 512
                || pattern.starts_with('/')
                || pattern.split('/').any(|part| part == "..")
            {
                return false;
            }
            glob::Pattern::new(pattern).is_ok_and(|pattern| {
                pattern.matches_path_with(
                    relative,
                    glob::MatchOptions {
                        require_literal_separator: true,
                        require_literal_leading_dot: true,
                        ..glob::MatchOptions::new()
                    },
                )
            })
        })
}

fn render(
    body: &str,
    skill: &SkillFull,
    raw: &str,
    chat_id: &str,
    skill_dir: Option<&Path>,
    root: Option<&Path>,
) -> Result<String, String> {
    let positional =
        shell_words::split(raw).map_err(|e| format!("Invalid skill arguments: {e}"))?;
    let positional = crate::at_commands::execute_at::arguments_with_paths(positional);
    let mut named = std::collections::BTreeMap::new();
    for (name, value) in metadata_strings(skill, "arguments")
        .into_iter()
        .zip(&positional)
    {
        named.insert(name, value.as_str());
    }
    for word in &positional {
        if let Some((key, value)) = word.trim_start_matches("--").split_once('=') {
            named.insert(key, value);
        }
    }
    let dir = skill_dir.map(Path::to_string_lossy);
    let root = root.map(Path::to_string_lossy);
    static TOKENS: OnceLock<regex::Regex> = OnceLock::new();
    let regex = TOKENS.get_or_init(|| regex::Regex::new(r"\$ARGUMENTS\[([0-9]+)\]|\$\{([A-Za-z_][A-Za-z0-9_-]*|[0-9]+)\}|\$([A-Za-z_][A-Za-z0-9_]*|[0-9]+)").unwrap());
    let mut out = String::new();
    let mut previous = 0;
    let mut used_arguments = false;
    for caps in regex.captures_iter(body) {
        let matched = caps.get(0).unwrap();
        let replacement = if let Some(index) = caps.get(1) {
            used_arguments = true;
            Some(
                index
                    .as_str()
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| positional.get(i))
                    .map_or("", String::as_str),
            )
        } else {
            let key = caps.get(2).or_else(|| caps.get(3)).unwrap().as_str();
            match key {
                "ARGUMENTS" => {
                    used_arguments = true;
                    Some(raw)
                }
                "CLAUDE_SESSION_ID" | "REFACT_CHAT_ID" => Some(chat_id),
                "CLAUDE_SKILL_DIR" | "REFACT_SKILL_DIR" => dir.as_deref(),
                "CLAUDE_PROJECT_DIR" | "REFACT_PROJECT_DIR" => root.as_deref(),
                _ if key.bytes().all(|c| c.is_ascii_digit()) => {
                    used_arguments = true;
                    // Legacy Refact $1 is one-based; portable $ARGUMENTS[n] is zero-based.
                    Some(
                        key.parse::<usize>()
                            .ok()
                            .and_then(|n| positional.get(n.checked_sub(1)?))
                            .map_or("", String::as_str),
                    )
                }
                _ => named.get(key).copied().inspect(|_| used_arguments = true),
            }
        };
        let replacement = replacement.unwrap_or(matched.as_str());
        if out.len() + (matched.start() - previous) + replacement.len() > MAX_INSTRUCTION_BYTES {
            return Err("Rendered skill instructions exceed size limit".into());
        }
        out.push_str(&body[previous..matched.start()]);
        out.push_str(replacement);
        previous = matched.end();
    }
    out.push_str(&body[previous..]);
    if !raw.is_empty() && !used_arguments {
        out.push_str("\n\nARGUMENTS: ");
        out.push_str(raw);
    }
    if out.len() > MAX_INSTRUCTION_BYTES {
        return Err("Rendered skill instructions exceed size limit".into());
    }
    Ok(out)
}

/// Engine-owned startup route. This is selected by the existing chat entry
/// point, not by a skill manifest, activation pin, argument, or user message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupWorkflow(&'static str);

impl StartupWorkflow {
    /// Called by Refact's mode dispatch after it has selected a mode. Selection
    /// here affects instructions only; it cannot change that mode or its policy.
    fn for_mode(mode: &str) -> Option<Self> {
        let mode_id = crate::call_validation::canonical_mode_id(mode).ok()?;
        builtin::startup_skill_id(&mode_id).map(Self)
    }

    /// Attach only when the effective prompt is the shared shipped prompt. A
    /// local replacement or model-specific prompt override stays on its own path.
    pub(crate) fn for_prompt(mode: &str, prompt: &str) -> Option<Self> {
        let workflow = Self::for_mode(mode)?;
        (builtin::load_reference(workflow.id(), "references/prompt.md")? == prompt)
            .then_some(workflow)
    }

    const PREAMBLE_KEY: &str = "refact_builtin_workflow";

    pub(crate) fn mark_preamble(self, system: &mut ChatMessage) {
        system
            .extra
            .insert(Self::PREAMBLE_KEY.into(), serde_json::json!(self.id()));
    }

    /// The effective system message already carries the single rendered copy.
    /// An older unmarked history stays unmarked on resume, as do custom prompts.
    pub fn from_preamble(mode: &str, active: &[ChatMessage]) -> Option<Self> {
        let workflow = Self::for_mode(mode)?;
        let system = active.first().filter(|message| message.role == "system")?;
        (system.extra.get(Self::PREAMBLE_KEY)?.as_str()? == workflow.id()).then_some(workflow)
    }

    pub(crate) fn id(self) -> &'static str {
        self.0
    }

    pub(crate) fn pin(self) -> Result<ActiveSkill, String> {
        let unavailable = || format!("Shipped workflow '{}' is unavailable", self.0);
        let pack = builtin::load_pack(self.0).ok_or_else(unavailable)?;
        let body =
            builtin::load_reference(self.0, "references/prompt.md").ok_or_else(unavailable)?;
        Ok(ActiveSkill {
            id: self.0.into(),
            revision: activation_revision(self.0.as_bytes(), pack, body),
            origin: Origin::BuiltinStartup,
            arguments: String::new(),
        })
    }

    async fn activate(self) -> Result<Activation, String> {
        let pack = resolve_skill(&SkillRoots::default(), self.0)
            .await
            .ok_or_else(|| format!("Shipped workflow '{}' is unavailable", self.0))?;
        activate_pack(&pack, Origin::BuiltinStartup, "", "", None)
            .await
            .map_err(Into::into)
    }
}

pub async fn activate(
    roots: &SkillRoots,
    id: &str,
    origin: Origin,
    arguments: &str,
    chat_id: &str,
    root: Option<&Path>,
) -> Result<Activation, Rejection> {
    if mcp_skills::is_id(id) {
        return Err(Rejection::MANUAL);
    }
    validate_available_skill_id(id).map_err(|_| Rejection::INVALID)?;
    let mut roots = roots.clone();
    // A pin or a setting names exactly one skill, so a short name never means a lent one.
    if !lent_skills::is_id(id) {
        roots.0.retain(|root| !is_lent(&root.source));
    }
    let pack = find_skill(&roots, id).await?;
    activate_resolved(&pack, origin, arguments, chat_id, root).await
}

/// A name without a namespace also finds the editor's skill, if no other skill has that name.
pub(crate) async fn find_skill(roots: &SkillRoots, id: &str) -> Result<ResolvedSkill, Rejection> {
    if builtin::get(id).is_some() {
        return resolve_skill(roots, id).await.ok_or(Rejection::INVALID);
    }
    let namespace = id.split_once(':').map(|(namespace, _)| namespace);
    let mut found = match namespace {
        Some(_) => resolve_skill_candidates(roots, id).await,
        None => resolve_skill_name(roots, id).await,
    };
    if let Some(pack) = found.winners.remove(id) {
        return Ok(pack);
    }
    let mut candidates = found.candidates.iter();
    if candidates.any(|candidate| candidate.id == id && !is_lent(&candidate.source)) {
        return Err(Rejection::INVALID);
    }
    let (lent_id, missing) = match namespace {
        None => (format!("{EDITOR_NAMESPACE}:{id}"), Rejection::NOT_FOUND),
        Some(EDITOR_NAMESPACE) => (id.to_owned(), Rejection::NOT_LENT),
        Some(_) => return Err(Rejection::NOT_FOUND),
    };
    let missing = lent_skills::problem(&found, &lent_id).unwrap_or(missing);
    let lent = found
        .winners
        .remove(&lent_id)
        .filter(|pack| is_lent(&pack.full.index.source))
        .ok_or(missing)?;
    if !found.winners.is_empty() {
        return Err(Rejection::AMBIGUOUS);
    }
    Ok(lent)
}

pub(crate) async fn activate_resolved(
    pack: &ResolvedSkill,
    origin: Origin,
    arguments: &str,
    chat_id: &str,
    root: Option<&Path>,
) -> Result<Activation, Rejection> {
    validate_resolved_origin(&pack.full, origin, arguments)?;
    activate_pack(pack, origin, arguments, chat_id, root).await
}

fn validate_resolved_origin(
    skill: &SkillFull,
    origin: Origin,
    arguments: &str,
) -> Result<(), Rejection> {
    if origin == Origin::BuiltinStartup {
        return Err(Rejection::STARTUP);
    }
    if matches!(skill.index.source, CommandSource::BuiltinRefact) {
        if !matches!(
            builtin::get(&skill.index.name).map(|entry| entry.kind),
            Some(BuiltinSkillKind::Capability)
        ) {
            return Err(Rejection::STARTUP);
        }
        if origin != Origin::Model || !arguments.is_empty() {
            return Err(Rejection::BUILTIN_ARGS);
        }
    }
    Ok(())
}

fn activation_revision(identity: &[u8], raw: &str, body: &str) -> String {
    let mut digest = Sha256::new();
    for value in [identity, raw.as_bytes(), body.as_bytes()] {
        digest.update(value.len().to_le_bytes());
        digest.update(value);
    }
    format!("{:x}", digest.finalize())
}

fn validate_activation(
    skill: &SkillFull,
    origin: Origin,
    arguments: &str,
) -> Result<(), Rejection> {
    if origin == Origin::Slash && !skill.index.user_invocable {
        return Err(Rejection::SLASH_DISABLED);
    }
    if !matches!(origin, Origin::Slash | Origin::BuiltinStartup)
        && skill.index.disable_model_invocation
    {
        return Err(Rejection::MANUAL);
    }
    if arguments.len() > MAX_ARGUMENT_BYTES {
        return Err(Rejection::ARGUMENTS);
    }
    if matches!(skill.index.source, CommandSource::BuiltinRefact)
        && (!skill.allowed_tools.is_empty() || !skill.disallowed_tools.is_empty())
    {
        return Err(Rejection::INVALID);
    }
    Ok(())
}

fn startup_prompt(id: &str) -> Result<&'static str, String> {
    builtin::load_reference(id, "references/prompt.md")
        .ok_or_else(|| format!("Shipped workflow '{id}' has no prompt"))
}

fn render_activation(
    body: &str,
    skill: &SkillFull,
    arguments: &str,
    chat_id: &str,
    skill_dir: Option<&Path>,
    root: Option<&Path>,
) -> Result<String, String> {
    if matches!(skill.index.source, CommandSource::BuiltinRefact) {
        if body.len() > MAX_INSTRUCTION_BYTES {
            return Err("Embedded skill instructions exceed size limit".into());
        }
        Ok(body.to_owned())
    } else {
        render(body, skill, arguments, chat_id, skill_dir, root)
    }
}

/// Check fixture eligibility without exposing the startup activation constructor.
pub fn supports_fixture_workflow(mode: &str) -> bool {
    StartupWorkflow::for_mode(mode).is_some()
}

/// Exercise the production matcher/activation rules without pins, file includes,
/// project paths, settings, tools, or chat state. Workflow cases test the trusted
/// startup selector, not an attempt to replay a builtin startup pin in a chat.
pub fn fixture_activation(
    skill: &SkillFull,
    prompt: &str,
    workflow_mode: Option<&str>,
) -> Result<Option<String>, String> {
    let origin = if let Some(mode) = workflow_mode {
        let startup = StartupWorkflow::for_mode(mode)
            .ok_or_else(|| "Mode has no shipped startup skill".to_owned())?;
        if !matches!(skill.index.source, CommandSource::BuiltinRefact)
            || startup.id() != skill.index.name
        {
            return Ok(None);
        }
        Origin::BuiltinStartup
    } else {
        if select_automatic_prompt_skills(std::slice::from_ref(&skill.index), prompt).is_empty()
            || validate_resolved_origin(skill, Origin::Automatic, "").is_err()
        {
            return Ok(None);
        }
        Origin::Automatic
    };
    validate_activation(skill, origin, "")?;
    diagnostics::requirements(skill)?;
    let (fork_agent, _) = invocation_route(skill)?;
    if origin == Origin::Automatic && requires_invocation(skill, fork_agent.is_some()) {
        return Ok(None);
    }
    let body = if origin == Origin::BuiltinStartup {
        startup_prompt(&skill.index.name)?
    } else {
        &skill.body
    };
    render_activation(body, skill, "", "", None, None).map(Some)
}

fn select_automatic_prompt_skills(
    indices: &[refact_skills::SkillIndex],
    text: &str,
) -> Vec<String> {
    let text = &text[..text.floor_char_boundary(text.len().min(8192))];
    super::skills_matcher::select_relevant_skills(indices, text, 2, 0.5)
}

async fn activate_pack(
    pack: &ResolvedSkill,
    origin: Origin,
    arguments: &str,
    chat_id: &str,
    root: Option<&Path>,
) -> Result<Activation, Rejection> {
    let skill = &pack.full;
    let id = &skill.index.name;
    validate_activation(skill, origin, arguments)?;
    diagnostics::requirements(skill)?;
    shell_words::split(arguments).map_err(|_| Rejection::ARGUMENTS)?;
    let embedded = matches!(skill.index.source, CommandSource::BuiltinRefact);
    let lent = is_lent(&skill.index.source);
    let companion_dir = (!embedded).then(|| skill.skill_dir.clone());
    use super::skills_context::{expand_skill_includes, SkillCompanions};
    let companions = if embedded {
        SkillCompanions::Embedded(id)
    } else {
        SkillCompanions::Directory(&skill.skill_dir)
    };
    let (fork_agent, background) = invocation_route(skill)?;
    let (body, mut context_paths) = if origin == Origin::BuiltinStartup {
        (
            startup_prompt(id)
                .map_err(|_| Rejection::INSTRUCTIONS)?
                .to_owned(),
            Vec::new(),
        )
    } else {
        let time = if lent {
            lent_skills::READ_TIME
        } else {
            Duration::MAX
        };
        tokio::time::timeout(time, expand_skill_includes(&skill.body, companions))
            .await
            .map_err(|_| Rejection::TOO_SLOW)?
            .map_err(|_| Rejection::INSTRUCTIONS)?
    };
    if !embedded {
        context_paths.push(pack.path.clone());
    }
    // Keep identical content from a different winner/checkout from inheriting an activation.
    // Embedded packs have no host path; their stable ID is their source identity. An editor's
    // folders move while the skill in them stays the same.
    let identity = if embedded || lent {
        id.as_bytes()
    } else {
        pack.path.as_os_str().as_encoded_bytes()
    };
    Ok(Activation {
        pin: ActiveSkill {
            id: id.clone(),
            revision: activation_revision(identity, &pack.raw_content, &body),
            origin,
            arguments: arguments.into(),
        },
        instructions: render_activation(
            &body,
            skill,
            arguments,
            chat_id,
            companion_dir.as_deref(),
            root,
        )
        .map_err(|_| Rejection::INSTRUCTIONS)?,
        companion_dir,
        raw_sha256: Sha256::digest(pack.raw_content.as_bytes()).into(),
        retain_after_update_in_run: None,
        remote: None,
        temporary_snapshot: None,
        temporary_lifetime: None,
        lent,
        base_dir: root.filter(|_| !embedded).map(Path::to_path_buf),
        context_paths,
        fork_agent,
        background,
        settings: SkillSettings::of(skill),
    })
}

pub(crate) async fn activate_remote(
    app: &AppState,
    model: &str,
    scope: Option<&ExecutionScope>,
    id: &str,
    arguments: &str,
) -> Result<Activation, String> {
    if arguments.len() > MAX_ARGUMENT_BYTES {
        return Err("Skill arguments exceed size limit".into());
    }
    let (remote, instructions) = mcp_skills::load(app, model, scope, id).await?;
    Ok(Activation {
        pin: ActiveSkill {
            id: id.into(),
            revision: mcp_skills::pin_revision(&remote).into(),
            origin: Origin::Slash,
            arguments: arguments.into(),
        },
        companion_dir: None,
        raw_sha256: Sha256::digest(instructions.as_bytes()).into(),
        retain_after_update_in_run: None,
        remote: Some(remote),
        temporary_snapshot: None,
        temporary_lifetime: None,
        lent: false,
        base_dir: None,
        context_paths: Vec::new(),
        fork_agent: None,
        background: false,
        instructions,
        settings: SkillSettings::default(),
    })
}

pub(crate) async fn activate_temporary(
    pack: &ResolvedSkill,
    snapshot: uuid::Uuid,
    origin: Origin,
    arguments: &str,
    chat_id: &str,
    project: &Path,
) -> Result<Activation, String> {
    let mut activation = activate_resolved(pack, origin, arguments, chat_id, Some(project)).await?;
    activation.pin.id = format!("temporary:{}", pack.full.index.name);
    activation.temporary_snapshot = Some(snapshot);
    Ok(activation)
}

fn requested_effort(skill: &SkillFull) -> Option<&str> {
    ["reasoning-effort", "reasoning_effort", "effort"]
        .into_iter()
        .find_map(|key| {
            skill
                .frontmatter
                .get(key)
                .and_then(serde_yaml::Value::as_str)
        })
}

fn requires_invocation(skill: &SkillFull, fork: bool) -> bool {
    !is_lent(&skill.index.source)
        && (fork || skill.model_override().is_some() || requested_effort(skill).is_some())
}

fn invocation_route(skill: &SkillFull) -> Result<(Option<String>, bool), Rejection> {
    let get = |key| {
        skill
            .frontmatter
            .get(key)
            .and_then(serde_yaml::Value::as_str)
    };
    let fork_agent = match get("context") {
        // A child agent has none of the editor's tools.
        _ if is_lent(&skill.index.source) => None,
        Some("fork") => Some(
            match get("agent").unwrap_or("subagent") {
                "Explore" => "explore",
                "general-purpose" => "subagent",
                agent => agent,
            }
            .to_owned(),
        ),
        None | Some("inline") if get("agent").is_none() => None,
        _ => return Err(Rejection::ROUTING),
    };
    let background = !is_lent(&skill.index.source)
        && skill
            .frontmatter
            .get("background")
            .and_then(serde_yaml::Value::as_bool)
            == Some(true);
    if background && fork_agent.is_none() {
        return Err(Rejection::ROUTING);
    }
    if skill.frontmatter.contains_key("hooks") {
        return Err(Rejection::HOOKS);
    }
    // Inspect only the source manifest body, never arguments or included data.
    if skill.body.contains("!`")
        || skill
            .body
            .lines()
            .any(|line| line.trim_start().starts_with("```!"))
    {
        return Err(match get("shell").unwrap_or("bash") {
            "bash" | "sh" | "powershell" | "pwsh" => Rejection::DYNAMIC_CONTEXT,
            _ => Rejection::UNSUPPORTED_SHELL,
        });
    }
    if get("shell").is_some() {
        return Err(Rejection::UNSUPPORTED_SHELL);
    }
    Ok((fork_agent, background))
}

impl Activation {
    pub(crate) fn invocation_review(&self) -> serde_json::Value {
        serde_json::json!({
            "route": if self.fork_agent.is_some() { "fork" } else { "inline" },
            "agent": self.fork_agent,
            "background": self.background,
            "model": self.settings.requested_model,
            "effort": self.settings.requested_effort,
            "allowed_tools": self.settings.allowed,
            "denied_tools": self.settings.denied,
        })
    }

    pub fn requires_invocation(&self) -> bool {
        self.remote.is_none()
            && (self.fork_agent.is_some()
                || self.settings.requested_model.is_some()
                || self.settings.requested_effort.is_some())
    }

    pub fn same_binding(&self, other: &Self) -> bool {
        self.pin == other.pin
            && self.temporary_snapshot == other.temporary_snapshot
            && match (&self.remote, &other.remote) {
                (Some(old), Some(new)) => old.same_binding(new),
                (None, None) => true,
                _ => false,
            }
    }
}

pub async fn resolve_chat_pin(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    pin: &ActiveSkill,
) -> Result<Activation, String> {
    if pin.id.starts_with("temporary:") {
        return super::temporary_skills::resolve_pin(session, pin).await;
    }
    let (chat_id, scope) = {
        let live = session.lock().await;
        (
            live.chat_id.clone(),
            ExecutionScope::from_thread(&live.thread),
        )
    };
    let roots = get_chat_skill_roots(app.clone(), scope.as_ref(), &chat_id).await;
    let projects = skill_project_dirs(app, scope.as_ref()).await;
    let active = activate(
        &roots,
        &pin.id,
        pin.origin,
        &pin.arguments,
        &chat_id,
        projects.last().map(PathBuf::as_path),
    )
    .await?;
    if active.pin != *pin {
        return Err(format!("Skill '{}' changed before activation", pin.id));
    }
    Ok(active)
}

pub async fn skill_projects(
    app: &AppState,
    thread: &refact_chat_api::ThreadParams,
    scope: Option<&ExecutionScope>,
) -> Vec<PathBuf> {
    if scope.is_some_and(ExecutionScope::is_enforced) {
        skill_project_dirs(app, scope).await
    } else if let Some(project) = thread
        .buddy_meta
        .as_ref()
        .and_then(|meta| meta.source_project.as_deref())
    {
        // Workflow metadata can narrow discovery to an open project, not add a root.
        crate::coordination::roots::resolve_source_workspace_root(app.gcx.clone(), Some(project))
            .await
            .into_iter()
            .collect()
    } else {
        skill_project_dirs(app, scope).await
    }
}

/// Mark only already-active instructions in currently running turns. Re-resolution
/// and callable grants remain live checks and never use this exception.
pub(super) async fn retain_in_flight_for_update(app: &AppState, root: &Path) {
    let sessions: Vec<_> = app.chat.sessions.read().await.values().cloned().collect();
    for session in sessions {
        let mut live = session.lock().await;
        if live.closed || live.turn_depth == 0 {
            continue;
        }
        let serial = live.run_serial;
        for skill in &mut live.active_skill_instances {
            if skill.companion_dir.as_deref() == Some(root) {
                skill.retain_after_update_in_run = Some(serial);
            }
        }
    }
}

pub async fn refresh_chat_skills(app: &AppState, session: &Arc<Mutex<ChatSession>>) {
    refresh_chat_skills_with_startup(app, session, None).await;
}

pub(crate) async fn refresh_chat_skills_with_startup(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    startup: Option<StartupWorkflow>,
) {
    refresh_chat_skills_for_generation(app, session, startup, None).await;
}

pub async fn refresh_chat_skills_for_generation(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    startup: Option<StartupWorkflow>,
    dispatch_model: Option<&str>,
) {
    use super::skills_context::{load_skills_config, SkillsAutoTrigger};
    use crate::yaml_configs::mode_scope::ScopeBinding;
    use refact_chat_api::SkillsStatus;
    let extension_generation = app
        .integrations
        .ext_cache_generation
        .load(std::sync::atomic::Ordering::Acquire);
    let (thread, observed_pins, message, user_id, lease, scheduled, known, run, mode_scope) = {
        let live = session.lock().await;
        let user = live.messages.iter().rfind(|msg| msg.role == "user");
        let scheduled = live
            .scheduled_skill_job
            .clone()
            .filter(|(_, id)| user.is_some_and(|m| m.message_id == *id));
        let message = user.map(|msg| msg.content.content_text_only());
        (
            live.effective_thread(),
            live.thread.active_skills.clone(),
            message,
            user.map(|m| m.message_id.clone()),
            live.runner_lease.as_ref().map(|(token, _)| token.clone()),
            scheduled,
            live.active_skill_instances
                .iter()
                .filter(|skill| {
                    skill.remote.is_some()
                        || skill.temporary_snapshot.is_some()
                        || skill.lent
                        || (live.turn_depth > 0
                            && skill.retain_after_update_in_run == Some(live.run_serial))
                })
                .cloned()
                .collect::<Vec<_>>(),
            (live.turn_depth > 0).then_some(live.run_serial),
            dispatch_model.map(|_| ScopeBinding::of(&live)),
        )
    };
    let scope = ExecutionScope::from_thread(&thread);
    let projects = skill_projects(app, &thread, scope.as_ref()).await;
    let remote_model = dispatch_model.unwrap_or(&thread.model);
    let remote_allowed = mcp_skills::eligible(&thread)
        && match &mode_scope {
            Some(binding) => {
                mcp_skills::mode_allowed_in_scope(
                    app,
                    &thread.mode,
                    remote_model,
                    &binding.resolve(&app.gcx),
                )
                .await
            }
            None => mcp_skills::mode_allowed(app, &thread.mode, remote_model).await,
        };
    let config = load_skills_config(app, &projects).await;
    let roots = get_chat_skill_roots_for_projects(app, projects.clone(), &thread.id).await;
    let project = projects.last().map(PathBuf::as_path);
    let mode = &config.auto_trigger;
    // A Refact-owned route gets only its embedded startup activation. Users
    // and models can still explicitly activate other skills in that chat.
    let configured_startup = startup.is_none() && *mode != SkillsAutoTrigger::Off;
    let scheduled_ids = scheduled
        .as_ref()
        .and_then(|(job, _)| config.workflows.get(job));
    let workflow = if configured_startup {
        scheduled_ids.or_else(|| {
            thread
                .buddy_meta
                .as_ref()
                .and_then(|meta| meta.workflow_id.as_ref())
                .and_then(|id| config.workflows.get(id))
        })
    } else {
        None
    };
    let binding = Binding::of(&thread);
    let mut rejected = Vec::new();
    let mut status = SkillsStatus {
        automatic_context_off: Some(*mode == SkillsAutoTrigger::Off),
        ..Default::default()
    };
    let mut active = Vec::new();
    let mut startup_invocation = None;
    // Re-derive the startup activation from server dispatch every time. Never
    // authorize it by reading a persisted pin; this also drops stale modes.
    if let Some(startup) = startup {
        match startup.activate().await {
            Ok(skill) => active.push(skill),
            Err(error) => status.diagnostics.push(error),
        }
    }
    // The one reserved startup slot cannot displace an active user skill or
    // its restrictions. Bound inspected pins as well as successfully loaded ones.
    for pin in observed_pins
        .iter()
        .flatten()
        .take(MAX_ACTIVE_SKILLS + 1)
        .filter(|pin| pin.origin != Origin::BuiltinStartup)
        .take(MAX_ACTIVE_SKILLS)
    {
        if active
            .iter()
            .any(|skill: &Activation| skill.pin.id == pin.id)
        {
            continue;
        }
        if mcp_skills::is_id(&pin.id) {
            if remote_allowed {
                if let Some(existing) = known.iter().find(|skill| skill.pin == *pin) {
                    if let Some(remote) = &existing.remote {
                        if mcp_skills::verify(
                            app,
                            remote_model,
                            scope.as_ref(),
                            &projects,
                            &pin.id,
                            remote,
                        )
                        .await
                        .is_ok()
                        {
                            active.push(existing.clone());
                            continue;
                        }
                    }
                }
            }
            rejected.push((pin.id.clone(), pin.origin, Rejection::REMOTE));
            status.diagnostics.push(format!(
                "{}: MCP activation revoked; invoke it again to approve the connected version",
                pin.id
            ));
            continue;
        }
        if pin.id.starts_with("temporary:") {
            match resolve_chat_pin(app, session, pin).await {
                Ok(activation) => active.push(activation),
                Err(_) => {
                    rejected.push((pin.id.clone(), pin.origin, Rejection::TEMPORARY));
                    status.diagnostics.push(format!(
                        "{}: temporary activation expired or unavailable",
                        pin.id
                    ));
                }
            }
            continue;
        }
        let configured = match pin.origin {
            Origin::Automatic => *mode == SkillsAutoTrigger::InjectFull,
            Origin::Preload => *mode != SkillsAutoTrigger::Off && config.preload.contains(&pin.id),
            Origin::Automation => {
                configured_startup
                    && if thread.buddy_meta.is_some() {
                        workflow.is_some_and(|ids| ids.contains(&pin.id))
                    } else {
                        config.workflows.values().any(|ids| ids.contains(&pin.id))
                    }
            }
            Origin::Slash | Origin::Model => true,
            Origin::BuiltinStartup => unreachable!(), // Derived from the startup route above.
        };
        if !configured {
            rejected.push((pin.id.clone(), pin.origin, Rejection::CONFIG));
            status.diagnostics.push(format!(
                "{}: activation revoked by skill startup configuration",
                pin.id
            ));
            continue;
        }
        if let Some(snapshot) = known.iter().find(|skill| {
            skill.pin == *pin && run.is_some() && skill.retain_after_update_in_run == run
        }) {
            active.push(snapshot.clone());
            continue;
        }
        match activate(
            &roots,
            &pin.id,
            pin.origin,
            &pin.arguments,
            &thread.id,
            project,
        )
        .await
        {
            Ok(skill) if skill.pin == *pin => active.push(skill),
            result => {
                let reason = result.err().unwrap_or(Rejection::CHANGED);
                let loaded = known.iter().find(|skill| skill.pin == *pin);
                if let Some(loaded) = loaded.filter(|_| reason == Rejection::TOO_SLOW) {
                    // The editor still lends it.
                    active.push(loaded.clone());
                    continue;
                }
                rejected.push((pin.id.clone(), pin.origin, reason));
                status
                    .diagnostics
                    .push(format!("{}: {}", pin.id, String::from(reason)));
            }
        }
    }
    // Saving a temporary snapshot must not introduce a second activation of
    // the same name via preload or matching in the enabling chat.
    let temporary_names: std::collections::HashSet<String> = active
        .iter()
        .filter(|skill| skill.temporary_snapshot.is_some())
        .filter_map(|skill| {
            skill
                .pin
                .id
                .strip_prefix(super::temporary_skills::SKILL_PREFIX)
                .map(str::to_owned)
        })
        .collect();
    if configured_startup {
        if let Some(ids) = scheduled_ids {
            // A new scheduled fire may invoke an already-pinned revision; a restored pin alone may not.
            for skill in active.iter().filter(|skill| {
                skill.pin.origin == Origin::Automation
                    && skill.requires_invocation()
                    && ids.contains(&skill.pin.id)
            }) {
                if startup_invocation.is_none() {
                    startup_invocation = Some(skill.clone());
                } else {
                    status.diagnostics.push(format!(
                        "{}: only one extended skill can run per reply",
                        skill.pin.id
                    ));
                }
            }
        }
        let requested = workflow
            .into_iter()
            .flatten()
            .map(|id| (id, Origin::Automation))
            .chain(config.preload.iter().map(|id| (id, Origin::Preload)));
        for (id, origin) in requested.take(MAX_ACTIVE_SKILLS) {
            if active.len() == MAX_ACTIVE_SKILLS
                || active.iter().any(|skill| &skill.pin.id == id)
                || observed_pins.iter().flatten().any(|pin| &pin.id == id)
                || temporary_names.contains(id)
            {
                continue;
            }
            match activate(&roots, id, origin, "", &thread.id, project).await {
                Ok(skill) => {
                    if skill.requires_invocation() {
                        if startup_invocation.is_some() {
                            status
                                .diagnostics
                                .push(format!("{id}: only one extended skill can run per reply"));
                            continue;
                        }
                        startup_invocation = Some(skill.clone());
                    }
                    active.push(skill);
                }
                Err(reason) => {
                    rejected.push((id.to_owned(), origin, reason));
                    status
                        .diagnostics
                        .push(format!("{id}: {}", String::from(reason)));
                }
            }
        }
    }
    let resolution = if *mode == SkillsAutoTrigger::Off {
        None
    } else {
        let mut resolution = super::skills::resolve_skills(&roots).await;
        status
            .diagnostics
            .extend(lent_skills::problems(&resolution));
        if let Err(error) = filter_skill_sources(app, remote_model, &mut resolution) {
            resolution.winners.clear();
            status.diagnostics.push(error);
        }
        Some(resolution)
    };
    let text = message.as_deref().unwrap_or_default();
    let eligible = resolution
        .as_ref()
        .map(eligible_indices)
        .unwrap_or_default();
    let (mut index, catalog) = resolution
        .as_ref()
        .map(|resolution| render_catalog(resolution, &eligible, text))
        .unwrap_or_default();
    status.available_count = catalog.offered.len();
    let lent_catalog = resolution
        .as_ref()
        .map(|resolution| {
            let lent = eligible.iter().filter(|index| is_lent(&index.source));
            render_catalog(resolution, &lent.cloned().collect::<Vec<_>>(), text)
        })
        .unwrap_or_default();
    if let Some(resolution) = resolution
        .as_ref()
        .filter(|_| configured_startup && *mode == SkillsAutoTrigger::InjectFull)
    {
        let paths = scoped_paths(project, scope.as_ref(), text);
        let mut candidates = Vec::new();
        for index in &eligible {
            let id = &index.name;
            let Some(pack) = resolution.winners.get(id) else {
                continue;
            };
            if temporary_names.contains(id)
                || requires_invocation(&pack.full, pack.full.context.as_deref() == Some("fork"))
            {
                continue;
            }
            if paths.iter().any(|path| matches_path(&pack.full, path)) {
                status.matched.push(id.clone());
                if status.matched.len() == 2 {
                    break;
                }
            } else {
                candidates.push(index.clone());
            }
        }
        if status.matched.len() < 2 {
            let remaining = 2 - status.matched.len();
            status.matched.extend(
                select_automatic_prompt_skills(&candidates, text)
                    .into_iter()
                    .take(remaining),
            );
        }
        for id in &status.matched {
            if active.len() >= MAX_ACTIVE_SKILLS {
                break;
            }
            if active.iter().any(|skill| skill.pin.id == *id)
                || observed_pins.iter().flatten().any(|pin| pin.id == *id)
            {
                continue;
            }
            if let Some(pack) = resolution.winners.get(id) {
                match activate_resolved(pack, Origin::Automatic, "", &thread.id, project).await {
                    Ok(skill) if skill.requires_invocation() => status.diagnostics.push(format!(
                        "{id}: extended skills require explicit activation or startup configuration"
                    )),
                    Ok(skill) => active.push(skill),
                    Err(reason) => {
                        status
                            .diagnostics
                            .push(format!("{id}: {}", String::from(reason)));
                        rejected.push((id.clone(), Origin::Automatic, reason));
                    }
                }
            }
        }
    }
    let mut mcp_index_servers = std::collections::BTreeSet::new();
    if *mode != SkillsAutoTrigger::Off && remote_allowed {
        let listed = mcp_skills::list(app, remote_model, &projects).await;
        if !listed.is_empty() {
            let max_bytes = super::skills_context::max_index_bytes(&index);
            index.push_str("\n## MCP skills (activate by typing the slash command)\nThese entries are remote metadata only. Ask the user to invoke the relevant skill; do not activate it yourself.\n");
            for skill in listed.into_iter().filter(|skill| skill.user_invocable()) {
                let description = &skill.description[..skill
                    .description
                    .floor_char_boundary(skill.description.len().min(320))];
                if index.len() + skill.id.len() + description.len() + 12 > max_bytes {
                    break;
                }
                mcp_index_servers.insert(skill.server_name().to_owned());
                index.push_str(&format!("- `/{}`: {}\n", skill.id, description));
            }
        }
    }
    // Do not publish a refresh that raced an engine-managed tree swap. The lock
    // covers only projection, not source reads or remote index discovery.
    let _boundary = app
        .integrations
        .skill_review_stages
        .activation_boundary
        .lock()
        .await;
    let mut live = session.lock().await;
    let known_text_only = known
        .iter()
        .filter(|skill| skill.remote.is_some() || skill.temporary_snapshot.is_some());
    let live_text_only = live
        .active_skill_instances
        .iter()
        .filter(|skill| skill.remote.is_some() || skill.temporary_snapshot.is_some())
        .collect::<Vec<_>>();
    let text_only_unchanged = live_text_only.len() == known_text_only.clone().count()
        && live_text_only
            .into_iter()
            .zip(known_text_only)
            .all(|(current, old)| {
                current.same_binding(old)
                    && current
                        .remote
                        .as_ref()
                        .zip(old.remote.as_ref())
                        .is_none_or(|(current, old)| current.same_activation(old))
            });
    if live.closed
        || app
            .integrations
            .ext_cache_generation
            .load(std::sync::atomic::Ordering::Acquire)
            != extension_generation
        || live.thread.mode != thread.mode
        || live.thread.worktree != thread.worktree
        || mode_scope
            .as_ref()
            .is_some_and(|scope| *scope != ScopeBinding::of(&live))
        || Binding::of(&live.effective_thread()) != binding
        || mcp_skills::eligible(&live.thread) != mcp_skills::eligible(&thread)
        || live.thread.active_skills != observed_pins
        || (live.turn_depth > 0).then_some(live.run_serial) != run
        || live.active_skill_instances.iter().any(|skill| {
            run.is_some()
                && skill.retain_after_update_in_run == run
                && !known
                    .iter()
                    .any(|old| old.pin == skill.pin && old.retain_after_update_in_run == run)
        })
        || !text_only_unchanged
        || live.runner_lease.as_ref().map(|(token, _)| token) != lease.as_ref()
    {
        return;
    }
    if let Some(scheduled) = scheduled {
        if live.scheduled_skill_job.as_ref() != Some(&scheduled)
            || !live
                .messages
                .iter()
                .rfind(|m| m.role == "user")
                .is_some_and(|m| m.message_id == scheduled.1)
        {
            return;
        }
        live.scheduled_skill_job = None;
    }
    live.skill_load_diagnostics.bind(binding);
    for (id, origin, reason) in rejected {
        live.skill_load_diagnostics.rejected(&id, origin, reason);
    }
    for skill in &active {
        live.skill_load_diagnostics.activated(&skill.pin.id);
    }
    live.skill_load_diagnostics.catalog = catalog;
    live.skill_load_diagnostics.lent_catalog = lent_catalog;
    live.skills_available_count = status.available_count;
    live.skill_model_index = index;
    live.tool_guide_mode = mode.clone();
    live.mcp_skill_index_servers = mcp_index_servers.into_iter().collect();
    let pins: Vec<_> = active.iter().map(|skill| skill.pin.clone()).collect();
    live.skills_included = pins.iter().map(|pin| pin.id.clone()).collect();
    if let Some(invocation) = startup_invocation {
        match user_id.filter(|_| {
            live.pending_skill_invocation.is_none()
                && live.skill_invocation.is_none()
                && live.runner_lease.is_none()
        }) {
            Some(user_id) => live.pending_skill_invocation = Some((invocation, user_id)),
            None => {
                status.diagnostics.push(format!(
                "{}: extended startup requires an admitted prompt and no other invocation or runner",
                invocation.pin.id,
            ));
            }
        }
    }
    let status_changed = live.thread.skills_status.as_ref() != Some(&status);
    live.thread.skills_status = Some(status);
    live.active_skill_instances = active;
    if observed_pins.as_deref().unwrap_or_default() != pins
        || live.thread.active_skill.is_some() && observed_pins.is_none()
    {
        live.install_skill_pins(pins);
    } else {
        if status_changed {
            live.emit_skill_projection();
        }
    }
}

pub fn filter_skill_sources(
    app: &AppState,
    model: &str,
    resolution: &mut refact_skills::SkillResolution,
) -> Result<(), String> {
    let filter = crate::privacy::filename_filter::committed(&app.gcx)?;
    let destination = crate::privacy::records::provider_destination(model);
    resolution.winners.retain(|_, pack| {
        pack.path.to_str().is_some()
            && filter
                .audit(&app.gcx, &destination, [pack.path.as_path()])
                .is_ok()
    });
    Ok(())
}

fn eligible_indices(resolution: &refact_skills::SkillResolution) -> Vec<refact_skills::SkillIndex> {
    resolution
        .available_indices()
        .into_iter()
        .filter(|index| {
            !index.disable_model_invocation
                && (matches!(index.source, CommandSource::BuiltinRefact)
                    || resolution.winners.get(&index.name).is_some_and(|pack| {
                        diagnostics::requirements(&pack.full).is_ok()
                            && invocation_route(&pack.full).is_ok()
                    }))
        })
        .collect()
}

pub fn local_catalog(
    resolution: &refact_skills::SkillResolution,
) -> (String, diagnostics::NoticeFacts) {
    render_catalog(resolution, &eligible_indices(resolution), "")
}

fn render_catalog(
    resolution: &refact_skills::SkillResolution,
    indices: &[refact_skills::SkillIndex],
    text: &str,
) -> (String, diagnostics::NoticeFacts) {
    if indices.is_empty() {
        return Default::default();
    }
    let (lent, own): (Vec<_>, Vec<_>) = indices
        .iter()
        .cloned()
        .partition(|index| is_lent(&index.source));
    let mut ordered: Vec<_> = own.iter().collect();
    ordered.sort_by_key(|index| !matches!(index.source, CommandSource::BuiltinRefact));
    let (mut catalog, mut offered) = if ordered.is_empty() {
        Default::default()
    } else {
        super::skills_context::model_index_text(&ordered)
    };
    // Reordering alone would send a second snapshot of every active body.
    if offered.len() < ordered.len() && !text.is_empty() {
        let relevant = select_automatic_prompt_skills(&own, text);
        if relevant.iter().any(|id| !offered.contains(id)) {
            ordered.sort_by_key(|index| {
                relevant
                    .iter()
                    .position(|id| *id == index.name)
                    .unwrap_or(usize::MAX)
            });
            (catalog, offered) = super::skills_context::model_index_text(&ordered);
        }
    }
    let mut omitted: Vec<_> = ordered.split_off(offered.len());
    if !lent.is_empty() {
        let mut lent: Vec<_> = lent.iter().collect();
        let listed = super::skills_context::push_lent_index(&mut catalog, &lent);
        omitted.extend(lent.split_off(listed.len()));
        offered.extend(listed);
    }
    let omitted = omitted
        .into_iter()
        .take(diagnostics::MAX_CATALOG_OMISSIONS)
        .map(|index| index.name.clone())
        .collect();
    let sources = offered
        .iter()
        .filter_map(|id| resolution.winners.get(id))
        .map(|pack| pack.path.clone())
        .collect();
    (
        catalog,
        diagnostics::NoticeFacts {
            offered,
            omitted,
            sources,
            ..Default::default()
        },
    )
}

fn scoped_paths(
    project: Option<&Path>,
    scope: Option<&ExecutionScope>,
    text: &str,
) -> Vec<PathBuf> {
    let Some(project) = project else {
        return vec![];
    };
    let Ok(project) = project.canonicalize() else {
        return vec![];
    };
    text.split_whitespace()
        .take(128)
        .filter_map(|word| {
            let word = word
                .trim_matches(|ch: char| {
                    matches!(ch, '`' | '\'' | '"' | ',' | ';' | '(' | ')' | '[' | ']')
                })
                .trim_start_matches('@');
            if word.len() > 512 || word.is_empty() {
                return None;
            }
            let path = Path::new(word);
            if path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            {
                return None;
            }
            let (candidate, root) = if let Some(scope) = scope {
                let resolved = scope.resolve_existing_path(path).ok()?;
                if resolved.outside_absolute_path || resolved.remapped_from.is_some() {
                    return None;
                }
                (resolved.path, dunce::simplified(&project))
            } else {
                (project.join(path).canonicalize().ok()?, project.as_path())
            };
            if !candidate.is_file() {
                return None;
            }
            candidate.strip_prefix(root).ok().map(Path::to_path_buf)
        })
        .collect()
}

/// Refuse a request if mode dispatch or pin state changed during preparation.
/// The pins are projections, never the source of authority for the startup route.
pub(crate) fn startup_matches(startup: Option<StartupWorkflow>, active: &[Activation]) -> bool {
    active
        .iter()
        .filter(|skill| skill.pin.origin == Origin::BuiltinStartup)
        .map(|skill| skill.pin.id.as_str())
        .eq(startup.map(StartupWorkflow::id))
}

pub fn is_private_snapshot_update(message: &ChatMessage) -> bool {
    is_skill_update(message) && message.extra.contains_key(skill_notice::PRIVATE_SNAPSHOT)
}

/// Return a new message only when the effective snapshot differs from the last
/// one in the active history. Never rewrite a prefix already sent to a provider.
pub fn next_skill_update(
    messages: &[ChatMessage],
    active: &[Activation],
    index: Option<&str>,
) -> Option<ChatMessage> {
    let can_load = index.is_some();
    next_skill_update_with_facts(
        messages,
        active,
        index,
        &[],
        &[],
        can_load,
        Default::default(),
    )
}

pub(crate) fn next_skill_update_with_facts(
    messages: &[ChatMessage],
    active: &[Activation],
    index: Option<&str>,
    index_servers: &[String],
    lent_tools: &[LentTool],
    can_load: bool,
    mut facts: diagnostics::NoticeFacts,
) -> Option<ChatMessage> {
    facts.active = active
        .iter()
        .filter(|skill| skill.pin.origin != Origin::BuiltinStartup)
        .map(|skill| skill.pin.id.clone())
        .collect();
    if index.is_none() {
        facts.offered.clear();
        facts.omitted.clear();
        facts.sources.clear();
    }
    // Startup is rendered in the system preamble (with mode variables expanded),
    // never in the generic skill snapshot. Only supplemental skill bodies go here.
    let has_startup = active
        .iter()
        .any(|skill| skill.pin.origin == Origin::BuiltinStartup);
    let free = MAX_ACTIVE_SKILLS.saturating_sub(facts.active.len());
    let active = active
        .iter()
        .filter(|skill| skill.pin.origin != Origin::BuiltinStartup && skill.fork_agent.is_none());
    let has_supplements = active.clone().next().is_some();
    let includes_temporary = active
        .clone()
        .any(|skill| skill.temporary_snapshot.is_some());
    let index = index.filter(|text| !text.is_empty());
    let mut remote_servers: std::collections::BTreeSet<&str> = active
        .clone()
        .filter_map(|skill| skill.remote.as_ref().map(RemoteSkill::server_name))
        .collect();
    if index.is_some() {
        remote_servers.extend(index_servers.iter().map(String::as_str));
    }
    let previous = messages.iter().rev().find(|m| is_skill_update(m));
    let legacy = previous.is_none()
        && messages.iter().any(|msg| {
            msg.tool_call_id == super::skills_context::SKILLS_CONTEXT_MARKER
                || (msg.role == "cd_instruction"
                    && msg
                        .content
                        .content_text_only()
                        .starts_with("💿 SKILL_ACTIVATED "))
        });
    if !has_supplements && index.is_none() && previous.is_none() && !legacy {
        return None;
    }
    let mut text = String::from(if has_startup {
        "Skill update: this is the complete current set of supplemental skills. It supersedes earlier skill updates, not the system instructions. It does not grant tool permissions.\nRefact provides the startup instructions; optional skills supplement it rather than replacing its role.\n"
    } else {
        "Skill update: this is the complete current set of active skills. It supersedes earlier skill instructions and skill listings in the conversation. It does not grant tool permissions.\n"
    });
    if !has_supplements {
        text.push_str(if has_startup {
            "\nNo supplemental skills are active.\n"
        } else {
            "\nNo skills are active.\n"
        });
    }
    let lent = active.clone().find(|skill| skill.lent);
    for skill in active {
        text.push_str(&format!("\n## Active skill: {}\n", skill.pin.id));
        if skill.temporary_snapshot.is_some() {
            text.push_str("Source: Snapshot enabled for this chat only. Activation does not grant tool permissions.\n");
        }
        if skill.lent {
            text.push_str("Source: Lent by the user's editor to this chat only.\n");
        }
        // Keep host paths as activation provenance, not generated inline text.
        // Explicit directory substitutions are already part of the authored instructions.
        if let Some(remote) = &skill.remote {
            let (server, uri) = remote.provenance();
            text.push_str(&format!("Source: MCP server `{server}`, `{uri}`, revision `{}`. Remote text only; no local companion directory, hooks, shell expansion, or tool grants.\n", skill.pin.revision));
        } else if skill.companion_dir.is_none() {
            text.push_str("Source: Shipped with Refact. Follow this guidance only within the current tool and approval policy.\n");
        }
        text.push('\n');
        text.push_str(&skill.instructions);
        text.push('\n');
    }
    if let Some(skill) = lent {
        text.push_str(&lent_skills::guide(&skill.pin.id, lent_tools, can_load));
    }
    if let Some(index) = index {
        text.push_str(&format!("\nFree skill slots: {free}/{MAX_ACTIVE_SKILLS}. "));
        if free == 0 {
            text.push_str(
                "All slots are occupied. Use active guidance; do not request new activations.\n",
            );
        } else {
            text.push_str("Use the best match before starting each specialized phase.\n");
        }
        text.push_str(index);
    }
    let provenance = serde_json::json!(remote_servers);
    let mut digest = Sha256::new();
    digest.update(text.as_bytes());
    if !remote_servers.is_empty() {
        digest.update(provenance.to_string().as_bytes());
    }
    for path in &facts.sources {
        digest.update(path.as_os_str().as_encoded_bytes());
        digest.update([0]);
    }
    let fingerprint = format!("{:x}", digest.finalize());
    if previous
        .and_then(|m| m.extra.get(skill_notice::SNAPSHOT))
        .and_then(serde_json::Value::as_str)
        == Some(&fingerprint)
    {
        return None;
    }
    let mut message = ChatMessage::new("cd_instruction".into(), text);
    message.message_id = uuid::Uuid::new_v4().to_string();
    message.tool_call_id = skill_notice::MARKER.into();
    message.extra.insert(
        skill_notice::SNAPSHOT.into(),
        serde_json::json!(fingerprint),
    );
    message
        .extra
        .insert(diagnostics::NOTICE_FACTS.into(), serde_json::json!(facts));
    if !remote_servers.is_empty() {
        message
            .extra
            .insert(mcp_skills::PROVENANCE_KEY.into(), provenance);
    }
    if includes_temporary {
        message.extra.insert(
            skill_notice::PRIVATE_SNAPSHOT.into(),
            serde_json::Value::Bool(true),
        );
    }
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::at_commands::at_commands::AtCommandsContext;
    use crate::ext::config_dirs::get_skill_roots;
    use refact_chat_api::{BuddyThreadMeta, ThreadParams, WorktreeMeta};

    fn write_pack(root: &Path, name: &str, fields: &str, body: &str) {
        let dir = root.join(".refact/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Sample {name} pack\n{fields}\n---\n{body}"),
        )
        .unwrap();
    }

    fn worktree(root: &Path) -> WorktreeMeta {
        serde_json::from_value(serde_json::json!({
            "id": "checkout", "kind": "subagent", "root": root,
            "source_workspace_root": root, "repo_root": root, "enforce": true,
        }))
        .unwrap()
    }

    async fn insert_chat(app: &AppState, id: &str, root: &Path) -> Arc<Mutex<ChatSession>> {
        let mut chat = ChatSession::new(id.into());
        chat.thread.worktree = Some(worktree(root));
        let chat = Arc::new(Mutex::new(chat));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), chat.clone());
        chat
    }

    fn ids(thread: &ThreadParams) -> Vec<&str> {
        thread
            .active_skills
            .iter()
            .flatten()
            .map(|pin| pin.id.as_str())
            .collect()
    }

    #[tokio::test]
    async fn full_skill_slots_explain_recovery_without_disclosing_or_replacing_pins() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let root = tempfile::tempdir().unwrap();
        write_pack(
            root.path(),
            "slot-test",
            "",
            "PRIVATE-INSTRUCTIONS $ARGUMENTS",
        );
        let scope = ExecutionScope::from_worktree(&worktree(root.path()));
        let roots = get_skill_roots(app, Some(&scope)).await;
        let mut chat = ChatSession::new("slots".into());
        let activation = activate(
            &roots,
            "slot-test",
            Origin::Model,
            "PRIVATE-ARGUMENT",
            "slots",
            Some(root.path()),
        )
        .await
        .unwrap();
        let mut startup = activation.clone();
        startup.pin.id = "startup".into();
        startup.pin.origin = Origin::BuiltinStartup;
        assert!(chat.apply_skill_activation(startup).unwrap());
        for index in 0..MAX_ACTIVE_SKILLS {
            let mut skill = activation.clone();
            skill.pin.id = format!("slot-{index}");
            assert!(chat.apply_skill_activation(skill.clone()).unwrap());
            assert!(!chat.apply_skill_activation(skill).unwrap());
        }
        assert_eq!(chat.free_skill_slots(), 0);
        let notice = next_skill_update(&[], &chat.active_skill_instances, Some("index")).unwrap();
        assert!(notice
            .content
            .content_text_only()
            .contains("All slots are occupied"));
        let before = chat.thread.active_skills.clone();
        let error = chat.apply_skill_activation(activation).unwrap_err();
        assert!(
            error.contains(&format!("{MAX_ACTIVE_SKILLS}/{MAX_ACTIVE_SKILLS}")),
            "{error}"
        );
        assert!(error.contains("already active"), "{error}");
        assert!(!error.contains("PRIVATE-"));
        assert_eq!(chat.thread.active_skills, before);
        assert_eq!(chat.active_skill_instances.len(), MAX_ACTIVE_SKILLS + 1);
    }

    #[tokio::test]
    async fn inline_activation_receipts_are_metadata_only_and_idempotent() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let root = tempfile::tempdir().unwrap();
        write_pack(
            root.path(),
            "receipt-skill",
            "",
            "PRIVATE-INSTRUCTIONS $ARGUMENTS",
        );
        let scope = ExecutionScope::from_worktree(&worktree(root.path()));
        let roots = get_skill_roots(app.clone(), Some(&scope)).await;
        for (chat_id, origin) in [
            ("receipt-slash", Origin::Slash),
            ("receipt-model", Origin::Model),
        ] {
            let session = insert_chat(&app, chat_id, root.path()).await;
            let activation = activate(
                &roots,
                "receipt-skill",
                origin,
                "PRIVATE-ARGUMENT",
                chat_id,
                Some(root.path()),
            )
            .await
            .unwrap();
            let mut live = session.lock().await;
            live.add_message(ChatMessage::new("user".into(), "Use receipt-skill".into()));
            assert!(live.admit_skill_invocation(activation.clone()).unwrap());
            assert!(!live.admit_skill_invocation(activation.clone()).unwrap());
            live.active_skill_instances.clear();
            assert!(live.admit_skill_invocation(activation).unwrap());
            assert_eq!(
                live.messages.len(),
                if origin == Origin::Slash { 2 } else { 1 }
            );
            live.drain_post_tool_side_effects();
            live.drain_post_tool_side_effects();
            assert_eq!(live.messages.len(), 2);
            let receipt = &live.messages[1];
            assert!(refact_core::chat_types::is_never_model_visible(receipt));
            let wire = serde_json::to_value(receipt).unwrap();
            assert_eq!(wire["event"]["source"], "skill.activation");
            assert_eq!(
                wire["event"]["payload"],
                serde_json::json!({"id": "receipt-skill", "origin": origin})
            );
            assert_eq!(wire["content"], "");
            assert!(!wire.to_string().contains("PRIVATE-"));
        }
    }

    #[tokio::test]
    async fn model_switch_reuses_only_an_admitted_matching_skill_snapshot() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let root = tempfile::tempdir().unwrap();
        write_pack(root.path(), "switch-skill", "", "INLINE BODY $ARGUMENTS");
        let scope = ExecutionScope::from_worktree(&worktree(root.path()));
        let roots = get_skill_roots(app.clone(), Some(&scope)).await;
        let session = insert_chat(&app, "skill-switch", root.path()).await;
        let active = activate(
            &roots,
            "switch-skill",
            Origin::Model,
            "original",
            "skill-switch",
            Some(root.path()),
        )
        .await
        .unwrap();
        let mut live = session.lock().await;
        live.add_message(ChatMessage::new("user".into(), "Use switch-skill".into()));
        assert!(live.admit_skill_invocation(active.clone()).unwrap());
        live.drain_post_tool_side_effects();
        let pins = live.thread.active_skills.clone();
        let materialized =
            next_skill_update(&live.messages, &live.active_skill_instances, None).unwrap();
        assert!(materialized
            .content
            .content_text_only()
            .contains("INLINE BODY original"));

        // A pin and a prepared-but-unadmitted notice aren't evidence it was sent.
        let sanitize = crate::chat::trajectory_ops::sanitize_messages_for_model_switch;
        let mut unsent = live.messages.clone();
        sanitize(&mut unsent);
        assert!(next_skill_update(&unsent, &live.active_skill_instances, None).is_some());

        live.append_admitted_input(materialized.clone());
        let mut reopened: Vec<ChatMessage> =
            serde_json::from_value(serde_json::to_value(&live.messages).unwrap()).unwrap();
        sanitize(&mut reopened);
        let same = next_skill_update(&reopened, &live.active_skill_instances, None);
        assert!(
            same.is_none(),
            "a model switch must not append the same admitted snapshot"
        );
        assert_eq!(live.thread.active_skills, pins);
        assert_eq!(
            serde_json::to_value(reopened.last().unwrap()).unwrap(),
            serde_json::to_value(materialized).unwrap()
        );

        let mut changed = active;
        changed.pin.revision = "new-revision".into();
        changed.instructions = "INLINE BODY changed".into();
        let update = next_skill_update(&reopened, &[changed], None).unwrap();
        assert!(update
            .content
            .content_text_only()
            .contains("INLINE BODY changed"));
    }

    #[tokio::test]
    async fn skill_activation_slash_and_model_stay_ordered_and_isolated() {
        use crate::ext::slash_expand::expand_slash_command;
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write_pack(
            a.path(),
            "first-skill",
            "disable-model-invocation: true\nallowed-tools: [cat, activate_skill]\narguments: target",
            concat!(
                "FIRST: $ARGUMENTS ${target} $1 $ARGUMENTS[0] ${CLAUDE_SESSION_ID}\n",
                "Authored skill paths: ${REFACT_SKILL_DIR} | ${CLAUDE_SKILL_DIR}\n",
                "Authored project paths: ${REFACT_PROJECT_DIR} | ${CLAUDE_PROJECT_DIR}",
            ),
        );
        write_pack(
            a.path(),
            "second-skill",
            "user-invocable: false\nallowed-tools: [tree]\nmodel: other-model\neffort: high",
            "SECOND",
        );
        write_pack(b.path(), "first-skill", "", "OTHER CHECKOUT");
        std::fs::write(a.path().join(".refact/skills.yaml"), "auto_trigger: off\n").unwrap();
        let chat = insert_chat(&app, "activation-a", a.path()).await;
        let other = insert_chat(&app, "activation-b", b.path()).await;
        let scope = ExecutionScope::from_worktree(&worktree(a.path()));
        let raw = r#"/first-skill 'file name' --key='$1'"#;
        let activation = expand_slash_command(app.clone(), raw, Some(&scope), "activation-a")
            .await
            .unwrap()
            .unwrap()
            .skill_to_activate
            .unwrap();
        assert!(activation
            .instructions
            .contains("FIRST: 'file name' --key='$1' file name file name file name activation-a"));
        assert_eq!(activation.pin.origin, Origin::Slash);
        let dir = activation
            .companion_dir
            .as_deref()
            .unwrap()
            .display()
            .to_string();
        let root = activation
            .base_dir
            .as_deref()
            .unwrap()
            .display()
            .to_string();
        let authored_skill_paths = format!("Authored skill paths: {dir} | {dir}");
        let authored_project_paths = format!("Authored project paths: {root} | {root}");
        assert!(
            expand_slash_command(app.clone(), "/second-skill", Some(&scope), "activation-a")
                .await
                .unwrap()
                .is_none()
        );
        {
            let mut live = chat.lock().await;
            live.add_message(ChatMessage::new(
                "user".into(),
                "Use the first skill".into(),
            ));
            assert!(live.apply_skill_activation(activation.clone()).unwrap());
            assert!(!live.apply_skill_activation(activation).unwrap());
        }
        let ccx = Arc::new(Mutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                1,
                false,
                vec![],
                "activation-a".into(),
                None,
                String::new(),
                None,
                Some(worktree(a.path())),
            )
            .await,
        ));
        // Exercise the actual registered model tool, not a second implementation of resolution.
        let mut tool = crate::tools::tools_list::get_available_tools(app.gcx.clone())
            .await
            .into_iter()
            .find(|tool| tool.tool_description().name == "activate_skill")
            .unwrap();
        let args = |name: &str| {
            std::collections::HashMap::from([("name".into(), serde_json::json!(name))])
        };
        assert!(tool
            .tool_execute(ccx.clone(), &"call-1".into(), &args("first-skill"))
            .await
            .is_err());
        assert!(tool
            .tool_execute(ccx.clone(), &"call-2".into(), &args("second-skill"))
            .await
            .is_ok());
        assert!(tool
            .tool_execute(ccx.clone(), &"call-3".into(), &args("second-skill"))
            .await
            .unwrap_err()
            .contains("pending extended skill"));
        for _ in 0..2 {
            refresh_chat_skills(&app, &chat).await;
        }
        for (id, origin) in [("first-skill", "slash"), ("second-skill", "model")] {
            let report = diagnostics::explain(&app, &chat, Some(&scope), id)
                .await
                .unwrap();
            let report = serde_json::to_value(report).unwrap();
            assert!(
                report["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| { row["code"] == "active_pin" && row["origin"] == origin }),
                "{report}"
            );
            assert!(!report.to_string().contains("file name"));
            assert!(matches!(
                diagnostics::explain(&app, &other, Some(&scope), id).await,
                Err(diagnostics::ReadError::Stale)
            ));
        }
        let thread = {
            let live = chat.lock().await;
            assert_eq!(ids(&live.thread), ["first-skill", "second-skill"]);
            assert_eq!(live.thread.primary_skill(), Some("first-skill"));
            assert!(
                live.active_command.allowed_tools.is_empty(),
                "pack restrictions must never become approval exemptions"
            );
            assert!(!live.skill_allows_tool("cat") && !live.skill_allows_tool("tree"));
            assert_eq!(
                live.pending_skill_invocation
                    .as_ref()
                    .unwrap()
                    .0
                    .settings
                    .requested_model
                    .as_deref(),
                Some("other-model")
            );
            let mut projected = vec![ChatMessage::new(
                "user".into(),
                "original sent input".into(),
            )];
            let sent = serde_json::to_value(&projected[0]).unwrap();
            projected
                .push(next_skill_update(&projected, &live.active_skill_instances, None).unwrap());
            assert!(next_skill_update(&projected, &live.active_skill_instances, None).is_none());
            let notice = projected[1].content.content_text_only();
            assert!(notice.find("first-skill").unwrap() < notice.find("second-skill").unwrap());
            assert!(notice.contains(&authored_skill_paths));
            assert!(notice.contains(&authored_project_paths));
            assert!(!notice.contains("Skill directory:"));
            let checkpoint = serde_json::to_value(&projected).unwrap();
            projected.push(next_skill_update(&projected, &[], None).unwrap());
            assert_eq!(serde_json::to_value(&projected[..2]).unwrap(), checkpoint);
            assert_eq!(serde_json::to_value(&projected[0]).unwrap(), sent);
            assert!(projected[2]
                .content
                .content_text_only()
                .contains("No skills are active"));
            serde_json::from_value(serde_json::to_value(&live.thread).unwrap()).unwrap()
        };
        assert!(
            crate::agents::tool_authority::ensure_context_tool(&ccx, "cat")
                .await
                .is_err()
        );
        refresh_chat_skills(&app, &other).await;
        assert!(ids(&other.lock().await.thread).is_empty());
        let restored = Arc::new(Mutex::new(ChatSession::new_with_trajectory(
            "activation-a".into(),
            vec![],
            thread,
            "2026-01-01T00:00:00Z".into(),
            None,
            vec![],
            None,
        )));
        refresh_chat_skills(&app, &restored).await;
        assert_eq!(
            ids(&restored.lock().await.thread),
            ["first-skill", "second-skill"]
        );
        write_pack(a.path(), "first-skill", "", "NEW REVISION");
        refresh_chat_skills(&app, &restored).await;
        assert_eq!(ids(&restored.lock().await.thread), ["second-skill"]);
        let new_skill = expand_slash_command(app.clone(), raw, Some(&scope), "activation-a")
            .await
            .unwrap()
            .unwrap()
            .skill_to_activate
            .unwrap();
        assert!(restored
            .lock()
            .await
            .apply_skill_activation(new_skill)
            .unwrap());
        restored.lock().await.thread.worktree = Some(worktree(b.path()));
        refresh_chat_skills(&app, &restored).await;
        assert!(ids(&restored.lock().await.thread).is_empty());
    }

    #[test]
    fn skill_activation_preamble_preserves_legacy_and_custom_histories() {
        let yaml = crate::yaml_configs::project_configs_bootstrap::embedded_default(
            "modes",
            "review.yaml",
        )
        .unwrap();
        let shipped: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let prompt = shipped["prompt"].as_str().unwrap();
        let workflow = StartupWorkflow::for_prompt("REVIEW", prompt).unwrap();
        let edited = format!("{prompt}\nCustom review instruction.");
        assert!(StartupWorkflow::for_prompt("review", &edited).is_none());
        assert!(StartupWorkflow::for_prompt("plan", prompt).is_none());
        let mut history = vec![
            ChatMessage::new("system".into(), prompt.into()),
            ChatMessage::new("user".into(), "Review this".into()),
            ChatMessage::new("assistant".into(), "Old reply".into()),
        ];
        assert_eq!(StartupWorkflow::from_preamble("review", &history), None);
        workflow.mark_preamble(&mut history[0]);
        let saved = serde_json::to_vec(&history).unwrap();
        let resumed: Vec<ChatMessage> = serde_json::from_slice(&saved).unwrap();
        assert_eq!(
            StartupWorkflow::from_preamble("review", &resumed),
            Some(workflow)
        );
        // A fork can copy a preamble, but the old route cannot follow a mode change.
        assert_eq!(
            StartupWorkflow::from_preamble("task_planner", &resumed),
            None
        );
        assert_eq!(StartupWorkflow::from_preamble("plan", &resumed), None);
    }

    #[tokio::test]
    async fn skill_ranking_does_not_reissue_a_catalog_that_already_fits() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        write_pack(
            workspace.path(),
            "release-notes",
            "when_to_use: summarize changes",
            "BODY",
        );
        let chat = insert_chat(&app, "stable-index", workspace.path()).await;
        refresh_chat_skills(&app, &chat).await;
        let first = {
            let mut live = chat.lock().await;
            let index = live.skill_model_index.clone();
            live.add_message(ChatMessage::new("user".into(), "summarize changes".into()));
            index
        };
        refresh_chat_skills(&app, &chat).await;
        let live = chat.lock().await;
        assert!(first.contains("release-notes"));
        assert_eq!(live.skill_model_index, first);
    }

    #[tokio::test]
    async fn model_catalog_offers_shipped_capability_headers_without_activating_them() {
        const PYTHON: &str = "builtin:capability:refact-python-code-mode";
        const WORKFLOW: &str = "builtin:workflow:refact-workflow-task-planner";
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write_pack(root, "workspace-guide", "", "LOCAL BODY SENTINEL");
        write_pack(root, "blocked-shell", "shell: bash", "BLOCKED");
        write_pack(
            root,
            "blocked-platform",
            if cfg!(target_os = "linux") {
                "metadata: {openclaw: {os: [darwin]}}"
            } else {
                "metadata: {openclaw: {os: [linux]}}"
            },
            "BLOCKED",
        );
        write_pack(
            root,
            "manual-guide",
            "disable-model-invocation: true",
            "MANUAL BODY",
        );
        for i in 0..64 {
            write_pack(root, &format!("z-guide-{i:02}"), "", "OTHER BODY");
        }
        write_pack(
            root,
            "zz-last",
            "when_to_use: compare rainfall forecasts",
            "LAST BODY",
        );
        let chat = insert_chat(&app, "capability-headers", root).await;
        chat.lock().await.add_message(ChatMessage::new(
            "user".into(),
            "compare rainfall forecasts".into(),
        ));
        refresh_chat_skills(&app, &chat).await;
        let offered = {
            let live = chat.lock().await;
            assert!(live.active_skill_instances.is_empty());
            let facts = live.skill_load_diagnostics.catalog.clone();
            let update = next_skill_update_with_facts(
                &[],
                &live.active_skill_instances,
                Some(&live.skill_model_index),
                &[],
                &[],
                true,
                facts.clone(),
            )
            .unwrap();
            let text = update.content.content_text_only();
            assert!(text.contains(PYTHON) && text.contains("workspace-guide"));
            assert!(!text.contains(WORKFLOW) && !text.contains("manual-guide"));
            assert!(!text.contains("blocked-shell") && !text.contains("blocked-platform"));
            assert_eq!(live.skills_available_count, facts.offered.len());
            assert_eq!(live.skills_available_count, text.matches("- **").count());
            assert_eq!(live.free_skill_slots(), MAX_ACTIVE_SKILLS);
            assert!(!text.contains("## Active skill:") && !text.contains("LOCAL BODY SENTINEL"));
            assert_eq!(facts.offered.first().map(String::as_str), Some("zz-last"));
            assert!(!text.contains("LAST BODY"));
            assert!(facts.offered.iter().any(|id| id == "workspace-guide"));
            assert!(facts.omitted.iter().any(|id| id == "z-guide-63"));
            assert!(!text.contains("z-guide-63"));
            assert!(next_skill_update_with_facts(
                &[update],
                &[],
                Some(&live.skill_model_index),
                &[],
                &[],
                true,
                facts.clone(),
            )
            .is_none());
            assert!(next_skill_update(&[], &[], None).is_none());
            facts.offered
        };
        for entry in builtin::index()
            .iter()
            .filter(|entry| entry.kind == BuiltinSkillKind::Capability)
        {
            assert!(
                offered.iter().any(|id| id == entry.id),
                "missing header for {}",
                entry.id,
            );
        }
        std::fs::write(root.join(".refact/skills.yaml"), "auto_trigger: off\n").unwrap();
        refresh_chat_skills(&app, &chat).await;
        let live = chat.lock().await;
        assert!(live.skill_model_index.is_empty());
        assert!(live.skill_load_diagnostics.catalog.offered.is_empty());
        assert_eq!(live.skills_available_count, 0);
    }

    #[tokio::test]
    async fn skill_activation_builtin_startup_and_capabilities_are_lazy_ordered_and_policy_neutral()
    {
        const REVIEW: &str = "builtin:workflow:refact-workflow-review";
        const PLANNER: &str = "builtin:workflow:refact-workflow-task-planner";
        const PYTHON: &str = "builtin:capability:refact-python-code-mode";
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        // An ordinary skill may use the same basename. Neither it nor workspace
        // startup configuration can attach itself to the engine-owned workflow.
        write_pack(
            root,
            "refact-workflow-review",
            "allowed-tools: [cat]\ncontext: fork\nagent: Explore",
            "FAKE REVIEW",
        );
        std::fs::write(
            root.join(".refact/skills.yaml"),
            format!("auto_trigger: off\npreload: [\"{REVIEW}\", refact-workflow-review]\n",),
        )
        .unwrap();
        let chat = insert_chat(&app, "builtin-skills", root).await;
        let mut workflow_wire_pin = None;
        for (mode, expected, heading) in [
            ("review", REVIEW, "# How a review runs"),
            (
                "task_planner",
                PLANNER,
                "## 1) Start: Read Board and Plan Artifacts",
            ),
        ] {
            chat.lock().await.thread.mode = mode.into();
            let route = StartupWorkflow::for_mode(mode);
            refresh_chat_skills_with_startup(&app, &chat, route).await;
            refresh_chat_skills_with_startup(&app, &chat, route).await;
            let live = chat.lock().await;
            assert_eq!(ids(&live.thread), [expected]);
            assert_eq!(live.free_skill_slots(), MAX_ACTIVE_SKILLS);
            assert_eq!(live.thread.mode, mode);
            assert!(startup_matches(route, &live.active_skill_instances));
            assert!(next_skill_update(&[], &live.active_skill_instances, None).is_none());
            assert!(live.skill_model_index.is_empty());
            let skill = &live.active_skill_instances[0];
            assert_eq!(skill.pin.origin, Origin::BuiltinStartup);
            assert!(
                skill.instructions.contains(heading),
                "{}",
                skill.instructions
            );
            assert!(!skill.instructions.contains("FAKE REVIEW"));
            assert!(skill.companion_dir.is_none());
            assert!(live.active_command.allowed_tools.is_empty());
            assert!(live.skill_allows_tool("python") && live.skill_allows_tool("cat"));
            workflow_wire_pin = Some(skill.pin.clone());
        }

        std::fs::write(root.join(".refact/skills.yaml"), format!(
            "auto_trigger: inject_full\npreload: [refact-workflow-review, \"{REVIEW}\"]\nworkflows:\n  hijack: [refact-workflow-review]\n",
        )).unwrap();
        {
            let mut live = chat.lock().await;
            live.thread.buddy_meta = Some(BuddyThreadMeta {
                is_buddy_chat: true,
                buddy_chat_kind: "workflow".into(),
                workflow_id: Some("hijack".into()),
                source_chat_id: None,
                source_project: None,
                source_created_at: None,
            });
            live.add_message(ChatMessage::new(
                "user".into(),
                "Use the refact-workflow-review pack".into(),
            ));
        }
        refresh_chat_skills_with_startup(&app, &chat, StartupWorkflow::for_mode("task_planner"))
            .await;
        {
            let live = chat.lock().await;
            assert_eq!(ids(&live.thread), [PLANNER]);
            assert!(live.pending_skill_invocation.is_none());
        }
        std::fs::write(root.join(".refact/skills.yaml"), "auto_trigger: off\n").unwrap();
        let scope = ExecutionScope::from_worktree(&worktree(root));
        let ccx = Arc::new(Mutex::new(
            AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                1,
                false,
                vec![],
                "builtin-skills".into(),
                None,
                String::new(),
                None,
                Some(worktree(root)),
            )
            .await,
        ));
        let mut tool = crate::tools::tools_list::get_available_tools(app.gcx.clone())
            .await
            .into_iter()
            .find(|tool| tool.tool_description().name == "activate_skill")
            .unwrap();
        let args = |name: &str| {
            std::collections::HashMap::from([("name".into(), serde_json::json!(name))])
        };
        let builtin_roots = get_skill_roots(app.clone(), Some(&scope)).await;
        assert!(activate(
            &builtin_roots,
            REVIEW,
            Origin::Automation,
            "",
            "other",
            None
        )
        .await
        .is_err());
        assert!(activate(
            &builtin_roots,
            REVIEW,
            Origin::BuiltinStartup,
            "",
            "other",
            None
        )
        .await
        .is_err());
        let call_id = "call".to_owned();
        assert!(tool
            .tool_execute(ccx.clone(), &call_id, &args(REVIEW))
            .await
            .is_err());
        let described = tool.tool_description();
        assert!(described.description.len() < 350);
        let (_, listing) = tool
            .tool_execute(ccx.clone(), &call_id, &args("builtin:catalog:capabilities"))
            .await
            .unwrap();
        let [crate::call_validation::ContextEnum::ChatMessage(listing)] = listing.as_slice() else {
            panic!("Expected a compact tool result");
        };
        let listing = listing.content.content_text_only();
        assert!(listing.contains(PYTHON) && listing.len() < 3500);
        assert!(!listing.contains("### Reading Code Mode results") && !listing.contains(REVIEW));
        assert_eq!(ids(&chat.lock().await.thread), [PLANNER]);

        for _ in 0..2 {
            tool.tool_execute(ccx.clone(), &call_id, &args(PYTHON))
                .await
                .unwrap();
            refresh_chat_skills_with_startup(
                &app,
                &chat,
                StartupWorkflow::for_mode("task_planner"),
            )
            .await;
        }
        {
            let live = chat.lock().await;
            assert_eq!(ids(&live.thread), [PLANNER, PYTHON]);
            let update = next_skill_update(&[], &live.active_skill_instances, None).unwrap();
            let text = update.content.content_text_only();
            assert_eq!(
                text.matches(&format!("## Active skill: {PYTHON}")).count(),
                1
            );
            assert!(!text.contains(PLANNER));
            assert!(text.contains("optional skills supplement"));
            assert!(text.contains("### Reading Code Mode results"));
            assert!(!text.contains("## Active skill: builtin:capability:refact-task-board"));
            assert!(text.len() < 12 * 1024);
            assert!(next_skill_update(&[update], &live.active_skill_instances, None).is_none());
            assert!(live.active_command.allowed_tools.is_empty());
            assert!(live.skill_allows_tool("python") && live.skill_allows_tool("cat"));
        }

        // A copied wire pin is inert in a chat without the engine-owned route.
        let other = insert_chat(&app, "no-startup", root).await;
        other
            .lock()
            .await
            .thread
            .set_active_skills(vec![workflow_wire_pin.unwrap()]);
        refresh_chat_skills(&app, &other).await;
        let other = other.lock().await;
        assert!(ids(&other.thread).is_empty());
        assert!(next_skill_update(
            &[],
            &other.active_skill_instances,
            Some(&other.skill_model_index)
        )
        .is_none());
    }

    #[tokio::test]
    async fn skill_invocation_rejects_exec_directives_without_reinterpreting_arguments_or_includes()
    {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write_pack(root, "cmd", "shell: bash", "!`echo no`");
        write_pack(root, "hook", "hooks: {Stop: []}", "instruction");
        write_pack(root, "companion", "", "@include details.txt\n$ARGUMENTS");
        std::fs::write(
            root.join(".refact/skills/companion/details.txt"),
            "!`companion content`",
        )
        .unwrap();
        let scope = ExecutionScope::from_worktree(&worktree(root));
        let roots = get_skill_roots(app, Some(&scope)).await;
        for origin in [
            Origin::Slash,
            Origin::Model,
            Origin::Preload,
            Origin::Automation,
        ] {
            for (id, reason) in [("cmd", "human approval"), ("hook", "hook trust")] {
                assert!(activate(&roots, id, origin, "", "fixture", Some(root))
                    .await
                    .map_err(String::from)
                    .unwrap_err()
                    .contains(reason));
            }
        }
        let activation = activate(
            &roots,
            "companion",
            Origin::Slash,
            "'!`argument content`'",
            "fixture",
            Some(root),
        )
        .await
        .unwrap();
        assert!(activation.instructions.contains("!`companion content`"));
        assert!(activation.instructions.contains("!`argument content`"));
        assert_eq!(activation.context_paths.len(), 2);
    }

    #[tokio::test]
    async fn skill_invocation_startup_is_one_shot_and_not_rearmed_on_restore() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write_pack(root, "fork", "context: fork\nagent: Explore", "CHILD ONLY");
        std::fs::write(
            root.join(".refact/skills.yaml"),
            "preload: [fork]\nworkflows:\n  nightly: [fork]\n",
        )
        .unwrap();
        let chat = insert_chat(&app, "startup-fork", root).await;
        chat.lock()
            .await
            .add_message(ChatMessage::new("user".into(), "test startup".into()));
        chat.lock().await.thread.buddy_meta = Some(BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: "workflow".into(),
            workflow_id: Some("nightly".into()),
            source_chat_id: None,
            source_project: None,
            source_created_at: None,
        });
        refresh_chat_skills(&app, &chat).await;
        let thread = {
            let mut live = chat.lock().await;
            let (invocation, _) = live
                .pending_skill_invocation
                .take()
                .expect("configured invocation");
            assert_eq!(invocation.pin.origin, Origin::Automation);
            assert_eq!(invocation.fork_agent.as_deref(), Some("explore"));
            assert!(next_skill_update(&[], &live.active_skill_instances, None).is_none());
            live.thread.clone()
        };
        refresh_chat_skills(&app, &chat).await;
        assert!(chat.lock().await.pending_skill_invocation.is_none());
        let restored = Arc::new(Mutex::new(ChatSession::new_with_trajectory(
            "startup-fork".into(),
            vec![],
            thread,
            "2026-01-01T00:00:00Z".into(),
            None,
            vec![],
            None,
        )));
        refresh_chat_skills(&app, &restored).await;
        let live = restored.lock().await;
        assert_eq!(ids(&live.thread), ["fork"]);
        assert!(live.pending_skill_invocation.is_none());
        assert!(live.skill_invocation.is_none());
    }

    #[test]
    fn unscoped_file_hints_preserve_a_long_project_relative_path() {
        let workspace = crate::test_paths::tempdir();
        let relative = PathBuf::from("a".repeat(140)).join("b".repeat(140));
        let file = workspace.path().join(&relative);
        std::fs::create_dir(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"").unwrap();
        assert_eq!(
            scoped_paths(Some(workspace.path()), None, relative.to_str().unwrap()),
            vec![relative]
        );
    }

    #[tokio::test]
    async fn skill_trigger_hints_reach_the_index_and_only_eligible_auto_matches_take_slots() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        for (id, extra) in [
            ("a-manual", "disable-model-invocation: true"),
            ("b-blocked", "shell: bash"),
            ("c-fork", "context: fork"),
            ("d-release", ""),
        ] {
            write_pack(
                root,
                id,
                &format!("when_to_use: summarize release notes\n{extra}"),
                "BODY",
            );
        }
        let chat = insert_chat(&app, "trigger-hints", root).await;
        chat.lock().await.add_message(ChatMessage::new(
            "user".into(),
            "summarize release notes".into(),
        ));
        refresh_chat_skills(&app, &chat).await;
        {
            let live = chat.lock().await;
            assert!(live.active_skill_instances.is_empty());
            assert!(live.skill_model_index.contains("summarize release notes"));
            assert!(!live.skill_model_index.contains("a-manual"));
            assert!(!live.skill_model_index.contains("b-blocked"));
        }
        std::fs::write(
            root.join(".refact/skills.yaml"),
            "auto_trigger: inject_full\n",
        )
        .unwrap();
        refresh_chat_skills(&app, &chat).await;
        let live = chat.lock().await;
        assert_eq!(ids(&live.thread), ["d-release"]);
        assert_eq!(live.active_skill_instances[0].pin.origin, Origin::Automatic);
        assert_eq!(live.free_skill_slots(), MAX_ACTIVE_SKILLS - 1);
        assert!(live.pending_skill_invocation.is_none());
    }

    #[tokio::test]
    async fn skill_activation_workflow_preload_and_path_matching_are_bounded_and_idempotent() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let outside = tempfile::tempdir().unwrap();
        for dir in [root, outside.path()] {
            std::fs::create_dir(dir.join("docs")).unwrap();
            std::fs::write(dir.join("docs/check.md"), "example").unwrap();
        }
        write_pack(root, "workflow-skill", "", "BOOT");
        write_pack(
            root,
            "path-skill",
            "user-invocable: false\npaths: [docs/**/*.md]",
            "PATH",
        );
        write_pack(
            root,
            "manual-skill",
            "disable-model-invocation: true",
            "MANUAL",
        );
        std::fs::write(root.join(".refact/skills.yaml"), "auto_trigger: inject_full\npreload: [workflow-skill, manual-skill]\nworkflows:\n  example: [workflow-skill, workflow-skill]\n").unwrap();
        let chat = insert_chat(&app, "activation-workflow", root).await;
        {
            let mut chat = chat.lock().await;
            chat.thread.buddy_meta = Some(BuddyThreadMeta {
                is_buddy_chat: true,
                buddy_chat_kind: "workflow".into(),
                workflow_id: Some("example".into()),
                source_chat_id: None,
                source_project: None,
                source_created_at: None,
            });
            chat.add_message(ChatMessage::new(
                "user".into(),
                outside.path().join("docs/check.md").display().to_string(),
            ));
        }
        refresh_chat_skills(&app, &chat).await;
        {
            let mut live = chat.lock().await;
            assert_eq!(ids(&live.thread), ["workflow-skill"]);
            assert_eq!(
                live.active_skill_instances[0].pin.origin,
                Origin::Automation
            );
            live.add_message(ChatMessage::new(
                "user".into(),
                "Please open `docs/check.md`.".trim_end_matches('.').into(),
            ));
        }
        refresh_chat_skills(&app, &chat).await;
        refresh_chat_skills(&app, &chat).await;
        let live = chat.lock().await;
        assert_eq!(ids(&live.thread), ["workflow-skill", "path-skill"]);
        let first = next_skill_update(&live.messages, &live.active_skill_instances, None).unwrap();
        let text = first.content.content_text_only();
        assert!(text.find("BOOT").unwrap() < text.find("PATH").unwrap());
        assert!(next_skill_update(&[first], &live.active_skill_instances, None).is_none());
    }
}
