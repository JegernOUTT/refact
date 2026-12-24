//! Read-only explanation of resolution, activation and the last completed provider exchange.
//! The observation keeps IDs and fixed reason codes, never prompt text, arguments or raw errors.
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    extract::{Path as RoutePath, Query, State},
    http::StatusCode,
    Json,
};
use refact_chat_api::{SkillActivationOrigin as Origin, ThreadParams};
use refact_skills::{builtin, CommandSource, SkillCandidateStatus, SkillErrorCode, SkillFull};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{
    app_state::AppState, chat::types::ChatSession, wiring::integrations::mcp_skills,
    worktrees::scope::ExecutionScope,
};

use super::{
    config_dirs::get_chat_skill_roots_for_projects,
    skill_activation::skill_projects,
    skills_context::{load_skills_config, SkillsAutoTrigger, MAX_INDEXED, MAX_INDEXED_LENT},
};

pub(crate) const MAX_ID_BYTES: usize = 256;
const MAX_CANDIDATES: usize = 8;
const MAX_ATTEMPTS: usize = 16;
pub(super) const MAX_CATALOG_OMISSIONS: usize = 128;
pub(crate) use refact_chat_api::skill_notice::NOTICE_FACTS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Found,
    NotFound,
    Invalid,
    Shadowed,
    MissingRequirements,
    BlockedByPolicy,
    ManualOnly,
    OmittedByBudget,
    OfferedNotSelected,
    Selected,
    Active,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Stage {
    Resolver,
    Activation,
    Provider,
}

#[derive(Clone, Debug, Serialize)]
struct Row {
    stage: Stage,
    status: Status,
    code: &'static str,
    detail: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    winner_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
}

impl Row {
    fn new(stage: Stage, status: Status, code: &'static str, detail: &'static str) -> Self {
        Self {
            stage,
            status,
            code,
            detail,
            source: None,
            path: None,
            winner_path: None,
            origin: None,
        }
    }

    fn source(mut self, source: &CommandSource, path: &Path) -> Self {
        self.source = Some(match source {
            CommandSource::BuiltinRefact => "Shipped with Refact",
            CommandSource::GlobalClaude => "User .claude",
            CommandSource::GlobalRefact => "User .refact",
            CommandSource::GlobalAgents => "User .agents",
            CommandSource::ProjectClaude(_) => "Project .claude",
            CommandSource::ProjectRefact(_) => "Project .refact",
            CommandSource::ProjectAgents(_) => "Project .agents",
            CommandSource::InstalledPlugin(_) => "Installed plugin",
            CommandSource::AdditionalSkills {
                ..
            } => "Configured skills root",
            CommandSource::LentByEditor(_) => "Lent by the editor",
        });
        self.path = safe_path(path);
        self
    }
}

// Path metadata only: do not canonicalize symlink targets, disclose credentials in URL-like
// paths, or let control/bidi characters inject presentation or transcript content.
fn safe_path(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    if path.is_empty()
        || path.contains("://")
        || path.contains(['?', '#', '@', '='])
        || path.len() > 512
        || path.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return None;
    }
    Some(path.to_owned())
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() <= MAX_ID_BYTES
        && !id.is_empty()
        && id.split(':').count() <= 3
        && id
            .split(':')
            .all(|part| refact_skills::validate_skill_id(part).is_ok())
}

pub(super) fn resolver_reason(code: SkillErrorCode) -> (&'static str, &'static str) {
    use SkillErrorCode::*;
    match code {
        InvalidId => ("invalid_id", "The directory is not a valid skill identity."),
        MissingSkillFile => (
            "missing_skill_file",
            "The candidate has no readable SKILL.md entry.",
        ),
        UnsafePath => (
            "unsafe_path",
            "The candidate path did not pass containment checks.",
        ),
        NotRegularFile => ("not_regular_file", "The entry is not a regular file."),
        TooLarge => ("too_large", "The source exceeded the resolver limit."),
        NotUtf8 => ("not_utf8", "The skill file is not UTF-8."),
        Unreadable => ("unreadable", "The resolver could not read this source."),
        Frontmatter => ("frontmatter", "The skill has malformed frontmatter."),
        InvalidField => (
            "invalid_field",
            "A skill manifest field is missing or invalid.",
        ),
        NameMismatch => (
            "name_mismatch",
            "The manifest name does not match the skill directory.",
        ),
        DuplicateRoot => (
            "duplicate_root",
            "The same physical search root already participates in resolution.",
        ),
        TooSlow => (
            "too_slow",
            "The source was not read in time and is left out for now.",
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rejection(Status, &'static str, &'static str);

impl Rejection {
    pub(super) const NOT_FOUND: Self = Self(
        Status::NotFound,
        "not_found",
        "No valid pack resolved for this identity.",
    );
    pub(super) const NOT_LENT: Self = Self(
        Status::NotFound,
        "not_lent",
        "The editor does not lend this skill to the chat now.",
    );
    pub(super) const TOO_SLOW: Self = Self(
        Status::Unknown,
        "too_slow",
        "The editor's folder was not read in time. Try again in a moment.",
    );
    pub(super) const AMBIGUOUS: Self = Self(
        Status::Invalid,
        "ambiguous_name",
        "Several skills have this name. Use the full ID from the list of available skills.",
    );
    pub(super) const INVALID: Self = Self(
        Status::Invalid,
        "invalid_pack",
        "No valid pack resolved; see the resolver rows for the source details.",
    );
    pub(super) const MANUAL: Self = Self(
        Status::ManualOnly,
        "manual_only",
        "This skill does not allow model or automatic invocation.",
    );
    pub(super) const SLASH_DISABLED: Self = Self(
        Status::BlockedByPolicy,
        "slash_disabled",
        "The pack disables slash invocation.",
    );
    pub(super) const STARTUP: Self = Self(
        Status::BlockedByPolicy,
        "workflow_only",
        "Only Refact’s shipped workflow entry point can load this skill.",
    );
    pub(super) const BUILTIN_ARGS: Self = Self(
        Status::BlockedByPolicy,
        "capability_model_only",
        "The shipped capability requires the activation tool with no arguments.",
    );
    pub(super) const ARGUMENTS: Self = Self(
        Status::Invalid,
        "invalid_arguments",
        "The activation arguments were invalid or exceeded the limit.",
    );
    pub(super) const INSTRUCTIONS: Self = Self(
        Status::Invalid,
        "invalid_instructions",
        "Skill instructions could not be prepared within the activation limits.",
    );
    pub(super) const ROUTING: Self = Self(
        Status::Invalid,
        "invalid_routing",
        "Skill agent selection and background execution require context: fork.",
    );
    pub(super) const HOOKS: Self = Self(
        Status::BlockedByPolicy,
        "skill_hooks_blocked",
        "Skill-scoped hooks are blocked; project hook trust does not authorize an installed skill.",
    );
    pub(super) const DYNAMIC_CONTEXT: Self = Self(
        Status::BlockedByPolicy,
        "dynamic_context_blocked",
        "Automatic shell substitutions have no invocation-bound human approval.",
    );
    pub(super) const UNSUPPORTED_SHELL: Self = Self(
        Status::Invalid,
        "unsupported_shell",
        "The skill declares an unsupported shell or has no supported dynamic context directive.",
    );
    pub(super) const CONFIG: Self = Self(
        Status::BlockedByPolicy,
        "startup_config",
        "The chat’s startup configuration no longer allows this activation.",
    );
    pub(super) const CHANGED: Self = Self(
        Status::BlockedByPolicy,
        "revision_changed",
        "The resolved pack changed; activate the current revision again.",
    );
    pub(super) const REMOTE: Self = Self(
        Status::BlockedByPolicy,
        "remote_revoked",
        "The approved MCP activation is no longer available in this chat.",
    );
    pub(super) const TEMPORARY: Self = Self(
        Status::BlockedByPolicy,
        "temporary_expired",
        "The temporary activation is no longer valid in this chat and checkout.",
    );
    pub(crate) const LIMIT: Self = Self(
        Status::BlockedByPolicy,
        "activation_limit",
        "The chat did not admit this activation.",
    );
    const BAD_REQUIREMENTS: Self = Self(
        Status::Invalid,
        "invalid_requirements",
        "A supported prerequisite declaration is malformed or exceeds its limit.",
    );

    /// What is wrong with a lent skill, which the user cannot look up like one of their own.
    pub(super) fn unusable(code: SkillErrorCode) -> Self {
        let (code, detail) = resolver_reason(code);
        Self(Status::Invalid, code, detail)
    }

    fn row(self, origin: Origin) -> Row {
        let mut row = Row::new(Stage::Activation, self.0, self.1, self.2);
        row.origin = Some(origin);
        row
    }
}

impl From<Rejection> for String {
    fn from(reason: Rejection) -> Self {
        reason.2.to_owned()
    }
}

/// Check only supported public host facts. Never probe arbitrary environment-variable
/// presence from an untrusted manifest: even a presence bit can disclose credentials.
/// An unknown check is not a failure (including runtime/version and environment checks).
pub(super) fn requirements(skill: &SkillFull) -> Result<(), Rejection> {
    use refact_skills::preflight::{evaluate, requirements_from_frontmatter, CheckKind, Status};
    let mut req =
        requirements_from_frontmatter(&serde_yaml::Value::Mapping(skill.frontmatter.clone()))
            .map_err(|_| Rejection::BAD_REQUIREMENTS)?;
    let public_names = req
        .platforms
        .iter()
        .chain(&req.all_binaries)
        .chain(&req.any_binaries)
        .chain(&req.runtimes);
    if public_names.clone().count() + req.environment.len()
        > refact_skills::staged_review::MAX_PREREQUISITE_NAMES
        || public_names.into_iter().any(|name| name.len() > 64)
        || req.environment.iter().any(|name| name.as_str().len() > 64)
    {
        return Err(Rejection::BAD_REQUIREMENTS);
    }
    req.environment.clear();
    req.compatibility = None;
    let observations = super::skill_review::observe(
        &req,
        std::env::consts::OS,
        std::env::var_os("PATH").as_deref(),
        |_| false,
    );
    let report = evaluate(&req, &observations);
    let Some(missing) = report
        .checks
        .iter()
        .find(|check| check.status == Status::Missing)
    else {
        return Ok(());
    };
    let (code, detail) = match missing.kind {
        CheckKind::PlatformAnyOf => (
            "platform",
            "This platform is not among the declared alternatives.",
        ),
        CheckKind::Binary => (
            "binary",
            "A required executable was not found on the engine’s PATH.",
        ),
        CheckKind::BinaryAnyOf => (
            "binary_any_of",
            "None of the alternative executables were found on the engine’s PATH.",
        ),
        _ => return Ok(()),
    };
    Err(Rejection(self::Status::MissingRequirements, code, detail))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    scope: Option<ExecutionScope>,
    model: String,
    mode: String,
    source_project: Option<PathBuf>,
}

impl Binding {
    pub fn of(thread: &ThreadParams) -> Self {
        Self {
            scope: ExecutionScope::from_thread(thread),
            model: thread.model.clone(),
            mode: thread.mode.clone(),
            source_project: thread
                .buddy_meta
                .as_ref()
                .and_then(|meta| meta.source_project.as_deref())
                .map(PathBuf::from),
        }
    }
}

#[derive(Default)]
pub struct LiveDiagnostics {
    binding: Option<Binding>,
    attempts: VecDeque<(String, Origin, Rejection)>,
    pub catalog: NoticeFacts,
    /// The list for a mode that has only the lent skills.
    pub(crate) lent_catalog: (String, NoticeFacts),
    provider: Option<ProviderObservation>,
}

impl LiveDiagnostics {
    pub fn bind(&mut self, binding: Binding) {
        if self.binding.as_ref() != Some(&binding) {
            *self = Self {
                binding: Some(binding),
                ..Self::default()
            };
        }
    }

    pub(crate) fn rejected(&mut self, id: &str, origin: Origin, reason: Rejection) {
        if !valid_id(id) {
            return;
        }
        self.attempts
            .retain(|(prior, route, _)| prior != id || *route != origin);
        if self.attempts.len() == MAX_ATTEMPTS {
            self.attempts.pop_front();
        }
        self.attempts.push_back((id.to_owned(), origin, reason));
    }

    pub(crate) fn activated(&mut self, id: &str) {
        self.attempts.retain(|(prior, _, _)| prior != id);
    }

    pub(crate) fn observe(&mut self, observation: ProviderObservation, current: &Binding) {
        if &observation.binding == current && self.binding.as_ref() == Some(current) {
            self.provider = Some(observation);
        }
    }
}

/// Metadata attached to the generated snapshot; adapters do not serialize it as prompt text.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NoticeFacts {
    pub offered: Vec<String>,
    pub omitted: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) sources: Vec<PathBuf>,
    pub(crate) active: Vec<String>,
}

pub(crate) struct ProviderObservation {
    binding: Binding,
    facts: NoticeFacts,
    can_activate: bool,
    selected: Vec<String>,
}

impl ProviderObservation {
    pub(crate) fn from_request(
        binding: Binding,
        request: &refact_llm::canonical::LlmRequest,
    ) -> Self {
        let mut facts: NoticeFacts = request
            .messages
            .iter()
            .rev()
            .find(|message| super::skill_activation::is_skill_update(message))
            .and_then(|message| message.extra.get(NOTICE_FACTS))
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        for (ids, limit) in [
            (&mut facts.offered, MAX_INDEXED + MAX_INDEXED_LENT),
            (&mut facts.omitted, MAX_CATALOG_OMISSIONS),
            (
                &mut facts.active,
                super::skill_activation::MAX_ACTIVE_SKILLS,
            ),
        ] {
            ids.truncate(limit);
            ids.retain(|id| valid_id(id));
        }
        if let Some(startup) = super::skill_activation::StartupWorkflow::from_preamble(
            &binding.mode,
            &request.messages,
        ) {
            facts.active.insert(0, startup.id().to_owned());
        }
        use refact_llm::canonical::CanonicalToolChoice;
        let activation_allowed = match &request.tool_choice {
            Some(CanonicalToolChoice::None) => false,
            Some(CanonicalToolChoice::Function {
                name,
            }) => name == "activate_skill",
            _ => true,
        };
        let can_activate = activation_allowed
            && request.tools.iter().flatten().any(|tool| {
                tool.pointer("/function/name")
                    .and_then(serde_json::Value::as_str)
                    == Some("activate_skill")
            });
        Self {
            binding,
            facts,
            can_activate,
            selected: Vec::new(),
        }
    }

    pub(crate) fn offered_count(&self) -> usize {
        if self.can_activate {
            self.facts.offered.len()
        } else {
            0
        }
    }

    pub(crate) fn record_selection(&mut self, tool_calls: &[serde_json::Value]) {
        for call in tool_calls.iter().take(64) {
            if call
                .pointer("/function/name")
                .and_then(serde_json::Value::as_str)
                != Some("activate_skill")
            {
                continue;
            }
            let Some(raw) = call
                .pointer("/function/arguments")
                .and_then(serde_json::Value::as_str)
                .filter(|text| text.len() <= 16 * 1024)
            else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
                continue;
            };
            if let Some(id) = value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|id| valid_id(id))
            {
                if !self.selected.iter().any(|prior| prior == id) {
                    self.selected.push(id.to_owned());
                }
            }
        }
    }

    fn rows(&self, id: &str, rows: &mut Vec<Row>) {
        let has = |ids: &[String]| ids.iter().any(|item| item == id);
        let mut push =
            |status, code, detail| rows.push(Row::new(Stage::Provider, status, code, detail));
        if has(&self.facts.active) {
            push(
                Status::Active,
                "instructions_in_request",
                "Active instructions were included in the last observed provider request.",
            );
        }
        if has(&self.facts.omitted) {
            push(
                Status::OmittedByBudget,
                "catalog_limit",
                "This entry was beyond the catalog’s size limit on the last observed request.",
            );
        }
        if has(&self.selected) {
            push(Status::Selected, "activation_requested", "The provider reply requested activation. This is not proof that activation succeeded.");
        } else if self.can_activate && has(&self.facts.offered) && !has(&self.facts.active) {
            push(Status::OfferedNotSelected, "no_activation_call", "The last observed provider request listed this skill; the reply did not request its activation.");
        }
    }
}

#[derive(Serialize)]
pub struct Report {
    diagnostics: Vec<Row>,
    truncated: bool,
}

#[derive(Debug)]
pub enum ReadError {
    InvalidId,
    Stale,
}

pub async fn explain(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    expected_scope: Option<&ExecutionScope>,
    id: &str,
) -> Result<Report, ReadError> {
    if !valid_id(id) {
        return Err(ReadError::InvalidId);
    }
    let (thread, binding) = {
        let live = session.lock().await;
        let thread = live.effective_thread();
        let binding = Binding::of(&thread);
        if live.closed || binding.scope.as_ref() != expected_scope {
            return Err(ReadError::Stale);
        }
        (thread, binding)
    };
    let projects = skill_projects(app, &thread, expected_scope).await;
    let roots = get_chat_skill_roots_for_projects(app, projects.clone(), &thread.id).await;
    let config = load_skills_config(app, &projects).await;
    let mut rows = Vec::new();
    let mut truncated = false;
    if let Some(entry) = builtin::get(id) {
        rows.push(
            Row::new(
                Stage::Resolver,
                Status::Found,
                "builtin",
                "This identity is shipped with Refact.",
            )
            .source(&CommandSource::BuiltinRefact, Path::new("")),
        );
        if !matches!(entry.kind, builtin::BuiltinSkillKind::Capability) {
            rows.push(Rejection::STARTUP.row(Origin::Model));
        }
    } else if mcp_skills::is_id(id) || id.starts_with("temporary:") {
        // Never contact a server, resolve a URL, or reopen a previously approved source.
        if mcp_skills::is_id(id) {
            rows.push(Rejection::MANUAL.row(Origin::Model));
        }
    } else {
        let result = refact_skills::resolve_skill_candidates(&roots, id).await;
        let winner = result.winners.get(id);
        truncated = result.candidates.len() > MAX_CANDIDATES;
        // Always keep the winner, even when higher-priority invalid candidates fill the cap.
        let mut kept = 0;
        // The resolver visits low-priority roots first so later valid packs can win.
        // Explain the highest-priority candidates first without changing that resolution.
        for candidate in result.candidates.iter().rev() {
            if !matches!(candidate.status, SkillCandidateStatus::Active) {
                if kept >= MAX_CANDIDATES - usize::from(winner.is_some()) {
                    continue;
                }
                kept += 1;
            }
            let row = match &candidate.status {
                SkillCandidateStatus::Active => Row::new(
                    Stage::Resolver,
                    Status::Found,
                    "winner",
                    "This source currently wins skill resolution.",
                ),
                SkillCandidateStatus::Invalid {
                    reason,
                } => {
                    let (code, detail) = resolver_reason(reason.code);
                    Row::new(Stage::Resolver, Status::Invalid, code, detail)
                }
                SkillCandidateStatus::Shadowed {
                    winner_path,
                } => {
                    let mut row = Row::new(
                        Stage::Resolver,
                        Status::Shadowed,
                        "precedence",
                        "Another source for this identity takes precedence.",
                    );
                    row.winner_path = safe_path(winner_path);
                    row
                }
            };
            rows.push(row.source(&candidate.source, &candidate.path));
        }
        if result.candidates.is_empty() {
            rows.push(Row::new(
                Stage::Resolver,
                Status::NotFound,
                "not_found",
                "No source for this identity was found in this chat’s configured roots.",
            ));
        }
        let root_errors = result
            .root_diagnostics
            .iter()
            .filter(|root| root.reason.code != SkillErrorCode::DuplicateRoot);
        truncated |= root_errors.clone().count() > 2;
        for root in root_errors.take(2) {
            let (code, detail) = resolver_reason(root.reason.code);
            rows.push(
                Row::new(Stage::Resolver, Status::Invalid, code, detail)
                    .source(&root.source, &root.path),
            );
        }
        if let Some(pack) = winner {
            if !pack.full.index.user_invocable {
                rows.push(
                    Rejection::SLASH_DISABLED
                        .row(Origin::Slash)
                        .source(&pack.full.index.source, &pack.path),
                );
            }
            if pack.full.index.disable_model_invocation {
                rows.push(
                    Rejection::MANUAL
                        .row(Origin::Model)
                        .source(&pack.full.index.source, &pack.path),
                );
            } else if config.auto_trigger == SkillsAutoTrigger::Off {
                rows.push(Row::new(Stage::Activation, Status::BlockedByPolicy, "automatic_off", "Catalog injection and automatic activation are disabled; explicit activation is separate."));
            }
            if let Err(reason) = requirements(&pack.full) {
                rows.push(
                    reason
                        .row(Origin::Model)
                        .source(&pack.full.index.source, &pack.path),
                );
            }
        }
    }
    let live = session.lock().await;
    if live.closed || Binding::of(&live.effective_thread()) != binding {
        return Err(ReadError::Stale);
    }
    let state = &live.skill_load_diagnostics;
    if state.binding.as_ref() == Some(&binding) {
        for (_, origin, reason) in state.attempts.iter().filter(|(name, _, _)| name == id) {
            let row = reason.row(*origin);
            if !rows
                .iter()
                .any(|existing| existing.code == row.code && existing.origin == row.origin)
            {
                rows.push(row);
            }
        }
        if let Some(skill) = live
            .active_skill_instances
            .iter()
            .find(|skill| skill.pin.id == id)
        {
            let mut row = Row::new(
                Stage::Activation,
                Status::Active,
                "active_pin",
                "The skill is currently active in this chat.",
            );
            row.origin = Some(skill.pin.origin);
            rows.push(row);
        }
        if let Some(provider) = &state.provider {
            provider.rows(id, &mut rows);
        }
    }
    if !rows.iter().any(|row| row.stage != Stage::Resolver)
        && rows.iter().all(|row| row.status == Status::Found)
    {
        rows.push(Row::new(
            Stage::Provider,
            Status::Unknown,
            "not_observed",
            "No load outcome for this identity was observed in the current chat context.",
        ));
    }
    // Code Mode can return these same rows to a model. Honor filename privacy
    // for both surfaces instead of leaking a restricted source via the explanation.
    drop(live);
    let filter = crate::privacy::filename_filter::committed(&app.gcx).ok();
    let destination = crate::privacy::records::provider_destination(&thread.model);
    for row in &mut rows {
        for path in [&mut row.path, &mut row.winner_path] {
            if path.as_ref().is_some_and(|path| {
                !filter.as_ref().is_some_and(|filter| {
                    filter
                        .audit(&app.gcx, &destination, [Path::new(path)])
                        .is_ok()
                })
            }) {
                *path = None;
            }
        }
    }
    Ok(Report {
        diagnostics: rows,
        truncated,
    })
}

#[derive(Deserialize)]
pub struct DiagnosticQuery {
    name: String,
}

pub async fn handle(
    State(app): State<AppState>,
    RoutePath(chat_id): RoutePath<String>,
    Query(query): Query<DiagnosticQuery>,
) -> Result<Json<Report>, (StatusCode, &'static str)> {
    let session = app
        .chat
        .sessions
        .committed_session(&chat_id)
        .ok_or((StatusCode::NOT_FOUND, "No live chat"))?;
    let scope = ExecutionScope::from_thread(&session.lock().await.effective_thread());
    explain(&app, &session, scope.as_ref(), &query.name)
        .await
        .map(Json)
        .map_err(|error| match error {
            ReadError::InvalidId => (StatusCode::BAD_REQUEST, "Invalid skill identity"),
            ReadError::Stale => (
                StatusCode::CONFLICT,
                "The chat context changed; retry diagnostics",
            ),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::skill_activation::next_skill_update_with_facts;
    use refact_core::chat_types::ChatMessage;
    use refact_llm::canonical::LlmRequest;
    use serde_json::json;

    #[tokio::test]
    async fn skill_load_report_explains_precedence_without_leaking_manifest_text() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let temp = tempfile::tempdir().unwrap();
        let id = "load-diagnostics-order-test";
        for (root, content) in [
            (".refact", "---\nname: secret-manifest-value\ndescription: Bad name\n---\nSECRET BODY".to_owned()),
            (".agents", format!("---\nname: {id}\ndescription: Winning pack\ndisable-model-invocation: true\n---\nSECRET BODY")),
            (".claude", format!("---\nname: {id}\ndescription: Other pack\n---\nSECRET BODY")),
        ] {
            let pack = temp.path().join(root).join("skills").join(id);
            std::fs::create_dir_all(&pack).unwrap();
            std::fs::write(pack.join("SKILL.md"), content).unwrap();
        }
        let mut chat = ChatSession::new("load-diagnostics-order".into());
        chat.thread.worktree = Some(
            serde_json::from_value(json!({
                "id": "checkout", "kind": "subagent", "root": temp.path(),
                "source_workspace_root": temp.path(), "repo_root": temp.path(), "enforce": true,
            }))
            .unwrap(),
        );
        let scope = ExecutionScope::from_thread(&chat.thread);
        let chat = Arc::new(Mutex::new(chat));
        let report = explain(&app, &chat, scope.as_ref(), id).await.unwrap();
        let candidates = report
            .diagnostics
            .iter()
            .take(3)
            .map(|row| (row.status, row.source.unwrap(), row.code))
            .collect::<Vec<_>>();
        assert_eq!(
            candidates,
            [
                (Status::Invalid, "Project .refact", "name_mismatch"),
                (Status::Found, "Project .agents", "winner"),
                (Status::Shadowed, "Project .claude", "precedence"),
            ]
        );
        assert!(report
            .diagnostics
            .iter()
            .any(|row| row.status == Status::ManualOnly));
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("secret-manifest-value") && !json.contains("SECRET BODY"));
        assert!(explain(&app, &chat, scope.as_ref(), "no-pack-of-this-name")
            .await
            .unwrap()
            .diagnostics
            .iter()
            .any(|row| row.status == Status::NotFound));
        assert!(matches!(
            explain(&app, &chat, None, id).await,
            Err(ReadError::Stale)
        ));
        assert!(safe_path(Path::new("https://user:secret@host/private")).is_none());
    }

    #[test]
    fn skill_provider_observation_distinguishes_call_absence_selection_and_budget() {
        let thread = ThreadParams::default();
        let mut messages = vec![ChatMessage::new("user".into(), "hello".into())];
        messages.push(
            next_skill_update_with_facts(
                &messages,
                &[],
                Some("catalog"),
                &[],
                &[],
                true,
                NoticeFacts {
                    offered: vec!["first".into(), "second".into()],
                    omitted: vec!["third".into()],
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let req = LlmRequest::new("test".into(), messages).with_tools(
            vec![json!({"type":"function", "function":{"name":"activate_skill"}})],
            None,
        );
        let mut observation = ProviderObservation::from_request(Binding::of(&thread), &req);
        assert_eq!(observation.offered_count(), 2);
        let mut without_tools = req.clone();
        without_tools.tools = None;
        assert_eq!(
            ProviderObservation::from_request(Binding::of(&thread), &without_tools).offered_count(),
            0
        );
        let mut forced = req;
        forced.tool_choice = Some(refact_llm::canonical::CanonicalToolChoice::None);
        assert_eq!(
            ProviderObservation::from_request(Binding::of(&thread), &forced).offered_count(),
            0
        );
        observation.record_selection(&[json!({"function": {"name": "activate_skill", "arguments":
            "{\"name\":\"first\",\"arguments\":\"SECRET ARGUMENT\"}"}})]);
        for (id, status, code) in [
            ("first", Status::Selected, "activation_requested"),
            ("second", Status::OfferedNotSelected, "no_activation_call"),
            ("third", Status::OmittedByBudget, "catalog_limit"),
        ] {
            let mut rows = vec![];
            observation.rows(id, &mut rows);
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].status, rows[0].code), (status, code));
            assert!(!serde_json::to_string(&rows)
                .unwrap()
                .contains("SECRET ARGUMENT"));
        }
    }
}
