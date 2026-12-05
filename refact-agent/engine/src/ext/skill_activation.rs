//! Runtime activation: pack metadata can narrow tools, never grant approvals or routing.
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use refact_chat_api::{ActiveSkill, SkillActivationOrigin as Origin};
use sha2::{Digest, Sha256};

use crate::call_validation::ChatMessage;
use crate::ext::skills::{
    builtin::{self, BuiltinSkillKind},
    resolve_skill, validate_available_skill_id, CommandSource, ResolvedSkill, SkillFull,
    SkillRoots,
};

use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use crate::ext::config_dirs::{get_skill_roots, get_skill_roots_for_projects, skill_project_dirs};
use crate::worktrees::scope::ExecutionScope;
use std::sync::Arc;
use tokio::sync::Mutex;

pub(crate) const MAX_ACTIVE_SKILLS: usize = 8;
const MAX_ARGUMENT_BYTES: usize = 8192;
const MAX_INSTRUCTION_BYTES: usize = 96 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct Activation {
    pub pin: ActiveSkill,
    pub companion_dir: Option<PathBuf>,
    pub(crate) raw_sha256: [u8; 32],
    pub instructions: String,
    pub settings: SkillSettings,
    pub base_dir: Option<PathBuf>,
    pub context_paths: Vec<PathBuf>,
    pub fork_agent: Option<String>,
    pub background: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SkillSettings {
    allowed: Vec<String>,
    denied: Vec<String>,
    pub requested_model: Option<String>,
    pub requested_effort: Option<String>,
}

impl SkillSettings {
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
    root: Option<&Path>,
) -> Result<String, String> {
    let positional =
        shell_words::split(raw).map_err(|e| format!("Invalid skill arguments: {e}"))?;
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
    let dir = skill.skill_dir.to_string_lossy();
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
                "CLAUDE_SKILL_DIR" | "REFACT_SKILL_DIR" => Some(dir.as_ref()),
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
pub(crate) struct StartupWorkflow(&'static str);

impl StartupWorkflow {
    /// Called by Refact's mode dispatch after it has selected a mode. Selection
    /// here affects instructions only; it cannot change that mode or its policy.
    pub(crate) fn for_mode(mode_id: &str) -> Option<Self> {
        builtin::startup_skill_id(mode_id).map(Self)
    }

    fn id(self) -> &'static str {
        self.0
    }

    async fn activate(self) -> Result<Activation, String> {
        let pack = resolve_skill(&SkillRoots::default(), self.0)
            .await
            .ok_or_else(|| format!("Shipped workflow '{}' is unavailable", self.0))?;
        activate_pack(&pack, Origin::BuiltinStartup, "", "", None).await
    }
}

pub(crate) async fn activate(
    roots: &SkillRoots,
    id: &str,
    origin: Origin,
    arguments: &str,
    chat_id: &str,
    root: Option<&Path>,
) -> Result<Activation, String> {
    validate_available_skill_id(id).map_err(|e| format!("Invalid skill ID: {e}"))?;
    let pack = resolve_skill(roots, id)
        .await
        .ok_or_else(|| format!("Skill '{id}' not found"))?;
    activate_resolved(&pack, origin, arguments, chat_id, root).await
}

pub(crate) async fn activate_resolved(
    pack: &ResolvedSkill,
    origin: Origin,
    arguments: &str,
    chat_id: &str,
    root: Option<&Path>,
) -> Result<Activation, String> {
    let id = &pack.full.index.name;
    if origin == Origin::BuiltinStartup {
        return Err("Built-in startup activation requires an engine-owned entry point".into());
    }
    if matches!(pack.full.index.source, CommandSource::BuiltinRefact) {
        if !matches!(
            builtin::get(id).map(|entry| entry.kind),
            Some(BuiltinSkillKind::Capability)
        ) {
            return Err(format!(
                "Skill '{id}' is reserved for Refact workflow entry points"
            ));
        }
        if origin != Origin::Model || !arguments.is_empty() {
            return Err(format!(
                "Activate capability '{id}' with activate_skill and no arguments"
            ));
        }
    }
    activate_pack(pack, origin, arguments, chat_id, root).await
}

async fn activate_pack(
    pack: &ResolvedSkill,
    origin: Origin,
    arguments: &str,
    chat_id: &str,
    root: Option<&Path>,
) -> Result<Activation, String> {
    let skill = &pack.full;
    let id = &skill.index.name;
    if origin == Origin::Slash && !skill.index.user_invocable {
        return Err(format!("Skill '{id}' cannot be invoked as a slash command"));
    }
    if !matches!(origin, Origin::Slash | Origin::BuiltinStartup)
        && skill.index.disable_model_invocation
    {
        return Err(format!("Skill '{id}' is for manual invocation only"));
    }
    if arguments.len() > MAX_ARGUMENT_BYTES {
        return Err("Skill arguments exceed size limit".into());
    }
    let embedded = matches!(skill.index.source, CommandSource::BuiltinRefact);
    if embedded && (!skill.allowed_tools.is_empty() || !skill.disallowed_tools.is_empty()) {
        return Err("Embedded guides must not define tool policy".into());
    }
    use super::skills_context::{expand_skill_includes, SkillCompanions};
    let companions = if embedded {
        SkillCompanions::Embedded(id)
    } else {
        SkillCompanions::Directory(&skill.skill_dir)
    };
    let (fork_agent, background) = invocation_route(skill)?;
    let (body, mut context_paths) = expand_skill_includes(&skill.body, companions).await?;
    if !embedded {
        context_paths.push(pack.path.clone());
    }
    let mut digest = Sha256::new();
    // Keep identical content from a different winner/checkout from inheriting an activation.
    // Embedded packs have no host path; their stable ID is their source identity.
    let identity = if embedded {
        id.as_bytes()
    } else {
        pack.path.as_os_str().as_encoded_bytes()
    };
    for value in [identity, pack.raw_content.as_bytes(), body.as_bytes()] {
        digest.update(value.len().to_le_bytes());
        digest.update(value);
    }
    Ok(Activation {
        pin: ActiveSkill {
            id: id.clone(),
            revision: format!("{:x}", digest.finalize()),
            origin,
            arguments: arguments.into(),
        },
        companion_dir: (!embedded).then(|| skill.skill_dir.clone()),
        raw_sha256: Sha256::digest(pack.raw_content.as_bytes()).into(),
        base_dir: root.map(Path::to_path_buf),
        context_paths,
        fork_agent,
        background,
        instructions: if embedded {
            // Embedded packs have no host directory or template arguments.
            if body.len() > MAX_INSTRUCTION_BYTES {
                return Err("Embedded skill instructions exceed size limit".into());
            }
            body
        } else {
            render(&body, skill, arguments, chat_id, root)?
        },
        settings: SkillSettings {
            allowed: skill
                .allowed_tools
                .iter()
                .map(|name| crate::agents::tool_authority::canonical(name))
                .collect(),
            denied: skill
                .disallowed_tools
                .iter()
                .map(|name| crate::agents::tool_authority::canonical(name))
                .collect(),
            requested_model: skill.model_override().map(str::to_owned),
            requested_effort: ["reasoning-effort", "reasoning_effort", "effort"]
                .iter()
                .find_map(|key| {
                    skill
                        .frontmatter
                        .get(*key)
                        .and_then(serde_yaml::Value::as_str)
                })
                .map(str::to_owned),
        },
    })
}

fn invocation_route(skill: &SkillFull) -> Result<(Option<String>, bool), String> {
    let id = &skill.index.name;
    let get = |key| skill.frontmatter.get(key).and_then(serde_yaml::Value::as_str);
    let fork_agent = match get("context") {
        Some("fork") => Some(match get("agent").unwrap_or("subagent") {
            "Explore" => "explore",
            "general-purpose" => "subagent",
            agent => agent,
        }.to_owned()),
        None | Some("inline") if get("agent").is_none() => None,
        _ => return Err(format!("Skill '{id}': agent selection requires context: fork")),
    };
    let background = skill.frontmatter.get("background").and_then(serde_yaml::Value::as_bool) == Some(true);
    if background && fork_agent.is_none() {
        return Err(format!("Skill '{id}': background execution requires context: fork"));
    }
    if skill.frontmatter.contains_key("hooks") {
        return Err(format!("Skill '{id}': skill-scoped hooks are blocked; project hook trust does not authorize commands declared by an installed skill"));
    }
    // Inspect only the source manifest body, never arguments or included data.
    if skill.body.contains("!`") || skill.body.lines().any(|line| line.trim_start().starts_with("```!")) {
        let shell = get("shell").unwrap_or("bash");
        let reason = match shell {
            "bash" | "sh" | "powershell" | "pwsh" => "automatic shell substitutions have no invocation-bound human approval; use an explicitly approved shell tool call",
            _ => "unsupported shell for dynamic context",
        };
        return Err(format!("Skill '{id}': {shell}: {reason}"));
    }
    if let Some(shell) = get("shell") {
        return Err(format!("Skill '{id}': shell '{shell}' requires a supported dynamic context directive"));
    }
    Ok((fork_agent, background))
}

impl Activation {
    pub(crate) fn requires_invocation(&self) -> bool {
        self.fork_agent.is_some()
            || self.settings.requested_model.is_some()
            || self.settings.requested_effort.is_some()
    }
}

pub(crate) async fn resolve_chat_pin(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    pin: &ActiveSkill,
) -> Result<Activation, String> {
    let (chat_id, scope) = {
        let live = session.lock().await;
        (
            live.chat_id.clone(),
            ExecutionScope::from_thread(&live.thread),
        )
    };
    let roots = get_skill_roots(app.clone(), scope.as_ref()).await;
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

pub(crate) async fn refresh_chat_skills(app: &AppState, session: &Arc<Mutex<ChatSession>>) {
    refresh_chat_skills_with_startup(app, session, None).await;
}

pub(crate) async fn refresh_chat_skills_with_startup(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    startup: Option<StartupWorkflow>,
) {
    use super::skills_context::{load_skills_config, SkillsAutoTrigger};
    use refact_chat_api::SkillsStatus;
    let (thread, observed_pins, message, user_id, lease, scheduled) = {
        let live = session.lock().await;
        let user = live.messages.iter().rfind(|msg| msg.role == "user");
        let scheduled = live.scheduled_skill_job.clone().filter(|(_, id)| {
            user.is_some_and(|m| m.message_id == *id)
        });
        let message = user.map(|msg| msg.content.content_text_only());
        (
            live.thread.clone(),
            live.thread.active_skills.clone(),
            message,
            user.map(|m| m.message_id.clone()),
            live.runner_lease.as_ref().map(|(token, _)| token.clone()),
            scheduled,
        )
    };
    let scope = ExecutionScope::from_thread(&thread);
    let projects = if scope.as_ref().is_some_and(ExecutionScope::is_enforced) {
        skill_project_dirs(app, scope.as_ref()).await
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
        skill_project_dirs(app, scope.as_ref()).await
    };
    let config = load_skills_config(app, &projects).await;
    let roots = get_skill_roots_for_projects(app, projects.clone()).await;
    let project = projects.last().map(PathBuf::as_path);
    let mode = &config.auto_trigger;
    // A Refact-owned route gets only its embedded startup activation. Users
    // and models can still explicitly activate other skills in that chat.
    let configured_startup = startup.is_none() && *mode != SkillsAutoTrigger::Off;
    let scheduled_ids = scheduled.as_ref().and_then(|(job, _)| config.workflows.get(job));
    let workflow = if configured_startup {
        scheduled_ids.or_else(|| thread
            .buddy_meta
            .as_ref()
            .and_then(|meta| meta.workflow_id.as_ref())
            .and_then(|id| config.workflows.get(id)))
    } else {
        None
    };
    let mut status = SkillsStatus::default();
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
        let configured = match pin.origin {
            Origin::Automatic => *mode == SkillsAutoTrigger::InjectFull,
            Origin::Preload => *mode != SkillsAutoTrigger::Off && config.preload.contains(&pin.id),
            Origin::Automation => configured_startup && config.workflows.values()
                .any(|ids| ids.contains(&pin.id)),
            Origin::Slash | Origin::Model => true,
            Origin::BuiltinStartup => unreachable!(), // Derived from the startup route above.
        };
        if !configured {
            status.diagnostics.push(format!(
                "{}: activation revoked by skill startup configuration",
                pin.id
            ));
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
            Ok(_) => status.diagnostics.push(format!("{}: activation revoked (pack changed)", pin.id)),
            Err(reason) => status.diagnostics.push(format!("{}: activation revoked: {reason}", pin.id)),
        }
    }
    if configured_startup {
        if let Some(ids) = scheduled_ids {
            // A new scheduled fire may invoke an already-pinned revision; a restored pin alone may not.
            for skill in active.iter().filter(|skill| skill.pin.origin == Origin::Automation
                && skill.requires_invocation() && ids.contains(&skill.pin.id)) {
                if startup_invocation.is_none() {
                    startup_invocation = Some(skill.clone());
                } else {
                    status.diagnostics.push(format!("{}: only one extended skill can run per reply", skill.pin.id));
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
            {
                continue;
            }
            match activate(&roots, id, origin, "", &thread.id, project).await {
                Ok(skill) => {
                    if skill.requires_invocation() {
                        if startup_invocation.is_some() {
                            status.diagnostics.push(format!("{id}: only one extended skill can run per reply"));
                            continue;
                        }
                        startup_invocation = Some(skill.clone());
                    }
                    active.push(skill);
                }
                Err(error) => status.diagnostics.push(format!("{id}: {error}")),
            }
        }
    }
    let resolution = if *mode == SkillsAutoTrigger::Off {
        None
    } else {
        Some(super::skills::resolve_skills(&roots).await)
    };
    let indices = resolution
        .as_ref()
        .map(|resolution| resolution.indices())
        .unwrap_or_default();
    let available = resolution
        .as_ref()
        .map(|resolution| resolution.available_indices())
        .unwrap_or_default();
    status.available_count = available
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .count();
    let index = if indices.iter().any(|s| !s.disable_model_invocation) {
        // The activation tool has its own small embedded bootstrap. Do not
        // duplicate the capability catalog in every provider history.
        super::skills_context::model_index_text(&indices)
    } else {
        String::new()
    };
    if let Some(resolution) = resolution
        .as_ref()
        .filter(|_| configured_startup && *mode == SkillsAutoTrigger::InjectFull)
    {
        let text = message.as_deref().unwrap_or_default();
        let paths = scoped_paths(project, scope.as_ref(), text);
        let mut matched: Vec<_> = resolution
            .winners
            .values()
            .filter(|pack| {
                !pack.full.index.disable_model_invocation
                    && paths.iter().any(|path| matches_path(&pack.full, path))
            })
            .map(|pack| pack.full.index.name.clone())
            .take(2)
            .collect();
        let text = &text[..text.floor_char_boundary(text.len().min(8192))];
        for id in super::skills_matcher::select_relevant_skills(&indices, text, 2, 0.5) {
            if matched.len() < 2 && !matched.contains(&id) {
                matched.push(id);
            }
        }
        status.matched = matched.clone();
        for id in matched {
            if active.len() == MAX_ACTIVE_SKILLS
                || active.iter().any(|skill| skill.pin.id == id)
                || observed_pins.iter().flatten().any(|pin| pin.id == id)
            {
                continue;
            }
            if let Some(pack) = resolution.winners.get(&id) {
                match activate_resolved(pack, Origin::Automatic, "", &thread.id, project).await {
                    Ok(skill) if skill.requires_invocation() => status.diagnostics.push(format!(
                        "{id}: extended skills require explicit activation or startup configuration"
                    )),
                    Ok(skill) => active.push(skill),
                    Err(error) => status.diagnostics.push(format!("{id}: {error}")),
                }
            }
        }
    }
    let mut live = session.lock().await;
    if live.closed
        || live.thread.mode != thread.mode
        || live.thread.worktree != thread.worktree
        || live.thread.active_skills != observed_pins
        || live.runner_lease.as_ref().map(|(token, _)| token) != lease.as_ref()
    {
        return;
    }
    if let Some(scheduled) = scheduled {
        if live.scheduled_skill_job.as_ref() != Some(&scheduled) {
            return;
        }
        live.scheduled_skill_job = None;
    }
    live.skills_available_count = status.available_count;
    live.skill_model_index = index;
    let pins: Vec<_> = active.iter().map(|skill| skill.pin.clone()).collect();
    live.skills_included = pins.iter().map(|pin| pin.id.clone()).collect();
    if let Some(invocation) = startup_invocation {
        match user_id.filter(|_| live.pending_skill_invocation.is_none()
            && live.skill_invocation.is_none() && live.runner_lease.is_none()) {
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
            let candidate = if let Some(scope) = scope {
                let resolved = scope.resolve_existing_path(path).ok()?;
                if resolved.outside_absolute_path || resolved.remapped_from.is_some() {
                    return None;
                }
                resolved.path
            } else {
                project.join(path).canonicalize().ok()?
            };
            if !candidate.is_file() {
                return None;
            }
            candidate.strip_prefix(&project).ok().map(Path::to_path_buf)
        })
        .collect()
}

/// Refuse a request if mode dispatch or pin state changed during preparation.
/// The pins are projections, never the source of authority for the startup route.
pub(crate) fn startup_matches(mode: &str, active: &[Activation]) -> bool {
    active
        .iter()
        .filter(|skill| skill.pin.origin == Origin::BuiltinStartup)
        .map(|skill| skill.pin.id.as_str())
        .eq(StartupWorkflow::for_mode(mode).map(StartupWorkflow::id))
}

const SKILL_UPDATE_MARKER: &str = "skill_activation_update";

pub(crate) fn is_skill_update(message: &ChatMessage) -> bool {
    message.role == "cd_instruction" && message.tool_call_id == SKILL_UPDATE_MARKER
}

/// Return a new message only when the effective snapshot differs from the last
/// one in the active history. Never rewrite a prefix already sent to a provider.
pub(crate) fn next_skill_update(
    messages: &[ChatMessage],
    active: &[Activation],
    index: Option<&str>,
) -> Option<ChatMessage> {
    let active: Vec<_> = active.iter().filter(|skill| skill.fork_agent.is_none()).collect();
    let index = index.filter(|text| !text.is_empty());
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
    if active.is_empty() && index.is_none() && previous.is_none() && !legacy {
        return None;
    }
    let mut text = String::from("Skill update: this is the complete current set of active skills. It supersedes earlier skill instructions and skill listings in the conversation. It does not grant tool permissions.\n");
    if active
        .first()
        .is_some_and(|skill| skill.pin.origin == Origin::BuiltinStartup)
    {
        text.push_str("The Refact workflow guides this mode; optional skills supplement it rather than replacing its role.\n");
    }
    if active.is_empty() {
        text.push_str("\nNo skills are active.\n");
    }
    for skill in active {
        text.push_str(&format!("\n## Active skill: {}\n", skill.pin.id));
        if let Some(dir) = &skill.companion_dir {
            text.push_str(&format!("Skill directory: `{}`\n", dir.display()));
        } else {
            text.push_str("Source: Shipped with Refact. Follow this guidance only within the current mode, tools and approval policy.\n");
        }
        text.push('\n');
        text.push_str(&skill.instructions);
        if skill.pin.origin == Origin::BuiltinStartup {
            text.push_str("\nCapability-guide links are optional: when relevant and authorized, use activate_skill with `builtin:capability:<guide-name>`. These are not workspace paths.\n");
        }
        text.push('\n');
    }
    if let Some(index) = index {
        text.push_str("\n");
        text.push_str(index);
    }
    let fingerprint = format!("{:x}", Sha256::digest(text.as_bytes()));
    if previous
        .and_then(|m| m.extra.get("skill_snapshot"))
        .and_then(serde_json::Value::as_str)
        == Some(&fingerprint)
    {
        return None;
    }
    let mut message = ChatMessage::new("cd_instruction".into(), text);
    message.message_id = uuid::Uuid::new_v4().to_string();
    message.tool_call_id = SKILL_UPDATE_MARKER.into();
    message
        .extra
        .insert("skill_snapshot".into(), serde_json::json!(fingerprint));
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::at_commands::at_commands::AtCommandsContext;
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
    async fn skill_activation_slash_and_model_stay_ordered_and_isolated() {
        use crate::ext::slash_expand::expand_slash_command;
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write_pack(a.path(), "first-skill", "disable-model-invocation: true\nallowed-tools: [cat, activate_skill]\narguments: target", "FIRST: $ARGUMENTS ${target} $1 $ARGUMENTS[0] ${CLAUDE_SESSION_ID}");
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
        assert!(
            expand_slash_command(app.clone(), "/second-skill", Some(&scope), "activation-a")
                .await
                .unwrap()
                .is_none()
        );
        {
            let mut live = chat.lock().await;
            live.add_message(ChatMessage::new("user".into(), "Use the first skill".into()));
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
            .unwrap_err().contains("pending extended skill"));
        for _ in 0..2 {
            refresh_chat_skills(&app, &chat).await;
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
            assert_eq!(live.pending_skill_invocation.as_ref().unwrap().0.settings.requested_model.as_deref(), Some("other-model"));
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
            "allowed-tools: [cat]",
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
            ("review", REVIEW, "# Review workflow"),
            ("task_planner", PLANNER, "# Task Planner workflow"),
        ] {
            chat.lock().await.thread.mode = mode.into();
            let route = StartupWorkflow::for_mode(mode);
            refresh_chat_skills_with_startup(&app, &chat, route).await;
            refresh_chat_skills_with_startup(&app, &chat, route).await;
            let live = chat.lock().await;
            assert_eq!(ids(&live.thread), [expected]);
            assert_eq!(live.thread.mode, mode);
            assert!(startup_matches(mode, &live.active_skill_instances));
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
        assert_eq!(ids(&chat.lock().await.thread), [PLANNER]);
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
            assert!(text.find(PLANNER).unwrap() < text.find(PYTHON).unwrap());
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
    async fn skill_invocation_rejects_exec_directives_without_reinterpreting_arguments_or_includes() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write_pack(root, "cmd", "shell: bash", "!`echo no`");
        write_pack(root, "hook", "hooks: {Stop: []}", "instruction");
        write_pack(root, "companion", "", "@include details.txt\n$ARGUMENTS");
        std::fs::write(root.join(".refact/skills/companion/details.txt"), "!`companion content`").unwrap();
        let scope = ExecutionScope::from_worktree(&worktree(root));
        let roots = get_skill_roots(app, Some(&scope)).await;
        for origin in [Origin::Slash, Origin::Model, Origin::Preload, Origin::Automation] {
            for (id, reason) in [("cmd", "human approval"), ("hook", "hook trust")] {
                assert!(activate(&roots, id, origin, "", "fixture", Some(root)).await.unwrap_err().contains(reason));
            }
        }
        let activation = activate(&roots, "companion", Origin::Slash, "'!`argument content`'", "fixture", Some(root)).await.unwrap();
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
        std::fs::write(root.join(".refact/skills.yaml"), "preload: [fork]\nworkflows:\n  nightly: [fork]\n").unwrap();
        let chat = insert_chat(&app, "startup-fork", root).await;
        chat.lock().await.add_message(ChatMessage::new("user".into(), "test startup".into()));
        chat.lock().await.thread.buddy_meta = Some(BuddyThreadMeta {
            is_buddy_chat: true, buddy_chat_kind: "workflow".into(), workflow_id: Some("nightly".into()),
            source_chat_id: None, source_project: None, source_created_at: None,
        });
        refresh_chat_skills(&app, &chat).await;
        let thread = {
            let mut live = chat.lock().await;
            let (invocation, _) = live.pending_skill_invocation.take().expect("configured invocation");
            assert_eq!(invocation.pin.origin, Origin::Automation);
            assert_eq!(invocation.fork_agent.as_deref(), Some("explore"));
            assert!(next_skill_update(&[], &live.active_skill_instances, None).is_none());
            live.thread.clone()
        };
        refresh_chat_skills(&app, &chat).await;
        assert!(chat.lock().await.pending_skill_invocation.is_none());
        let restored = Arc::new(Mutex::new(ChatSession::new_with_trajectory(
            "startup-fork".into(), vec![], thread, "2026-01-01T00:00:00Z".into(), None, vec![], None,
        )));
        refresh_chat_skills(&app, &restored).await;
        let live = restored.lock().await;
        assert_eq!(ids(&live.thread), ["fork"]);
        assert!(live.pending_skill_invocation.is_none());
        assert!(live.skill_invocation.is_none());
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
