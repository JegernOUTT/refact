//! Read-only SEP-2640 transport on selected, connected MCP integrations.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use rmcp::model::{
    ClientRequest, GetSkillRequestParams, PaginatedRequestParams, ProtocolVersion,
    ReadResourceRequest, ReadResourceRequestParams, ResourceContents, ServerResult, Skill,
    SkillResource, SkillResources,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::timeout;

use super::mcp_interactions::server_name_from_config_path;
use super::session_mcp::{MCPConnectionStatus, McpClientSlot, McpRunningService, SessionMCP};
use crate::app_state::AppState;
use crate::integrations::integr_abstract::IntegrationConfirmation;
use crate::privacy::{destinations::mcp_destination, filename_filter::committed};
use crate::tools::tools_description::{match_command_against_confirm_deny, MatchConfirmDenyResult};
use crate::tools::tools_list::{load_integrations_cached, provider_of_model};
use crate::worktrees::scope::ExecutionScope;

pub(crate) const PREFIX: &str = "mcp:";
pub(crate) use refact_chat_api::skill_notice::MCP_PROVENANCE as PROVENANCE_KEY;
pub(crate) fn is_id(id: &str) -> bool {
    id.strip_prefix(PREFIX)
        .is_some_and(|rest| rest.contains(':'))
}
const MAX_SERVERS: usize = 16;
const MAX_SKILLS: usize = 64;
const MAX_PAGES: usize = 4;
const MAX_URI: usize = 512;
const MAX_FILES: usize = 32;
const MAX_FILE_BYTES: u64 = 32 * 1024;
const MAX_TOTAL_BYTES: u64 = 96 * 1024;
const MAX_FRONTMATTER: usize = 8 * 1024;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const UNAVAILABLE: &str = "MCP skill is unavailable, ambiguous, or not permitted";

#[derive(Clone)]
struct Server {
    name: String,
    namespace: String,
    config_path: String,
    generation: u64,
    launched_cfg: Value,
    confirmation: IntegrationConfirmation,
    slot: McpClientSlot,
    client: Arc<McpRunningService>,
    deadline: Duration,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The settings can contain credentials.
        f.debug_struct("SkillServer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(crate) struct ListedSkill {
    pub id: String,
    pub description: String,
    server: Server,
    entry: Skill,
}

impl ListedSkill {
    pub fn server_name(&self) -> &str {
        &self.server.name
    }

    pub fn user_invocable(&self) -> bool {
        self.entry
            .frontmatter
            .extra
            .get("user-invocable")
            .and_then(Value::as_bool)
            != Some(false)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteSkill {
    server: Server,
    model: String,
    scope: Option<ExecutionScope>,
    uri: String,
    revision: String,
    files: BTreeMap<String, SkillResource>,
    remaining: Arc<std::sync::atomic::AtomicU64>,
}

impl RemoteSkill {
    pub fn same_activation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.remaining, &other.remaining)
    }

    pub fn same_binding(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self.model == other.model
            && self.scope == other.scope
            && Arc::ptr_eq(&self.server.client, &other.server.client)
            && self.server.generation == other.server.generation
    }

    pub fn server_name(&self) -> &str {
        &self.server.name
    }

    pub fn provenance(&self) -> (&str, &str) {
        (&self.server.namespace, &self.uri)
    }
}

fn namespace(name: &str) -> String {
    name.chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn config_in_scope(app: &AppState, projects: &[PathBuf], config_path: &str) -> bool {
    let path = Path::new(config_path);
    let Some(dir) = path.parent() else {
        return false;
    };
    dir == app.gcx.config_dir.join("integrations.d")
        || projects
            .iter()
            .any(|project| dir == project.join(".refact/integrations.d"))
}

pub(crate) async fn mode_allowed(app: &AppState, mode: &str, model: &str) -> bool {
    use crate::yaml_configs::customization_registry::{get_mode_config, map_legacy_mode_to_id};
    !mode.eq_ignore_ascii_case("NO_TOOLS")
        && get_mode_config(app.gcx.clone(), map_legacy_mode_to_id(mode), Some(model))
            .await
            .is_some_and(|config| config.allow_mcp)
}

/// Generation uses the chat's committed mode, without waiting for a customization reload.
pub(crate) async fn mode_allowed_in_scope(
    app: &AppState,
    mode: &str,
    model: &str,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> bool {
    !mode.eq_ignore_ascii_case("NO_TOOLS")
        && crate::yaml_configs::mode_scope::committed_mode_config(&app.gcx, scope, mode, Some(model))
            .await
            .is_some_and(|config| config.allow_mcp)
}

pub(crate) fn eligible(thread: &refact_chat_api::ThreadParams) -> bool {
    thread.parent_id.is_none()
        && thread.buddy_meta.is_none()
        && thread.task_meta.is_none()
        && !thread.autonomous_no_confirm
}

fn privacy(app: &AppState, model: &str, server: &str) -> Result<(), String> {
    let policy = committed(&app.gcx)?;
    let access = policy.access_policy()?;
    if !access.tool_access.providers.is_empty()
        && (model.is_empty()
            || !access
                .tool_access
                .mcp_allowed(provider_of_model(model), server))
    {
        return Err("MCP skill access is restricted by privacy settings".into());
    }
    // Only server-originated identifiers are sent. No chat arguments, paths or workspace data.
    policy
        .audit(&app.gcx, &mcp_destination(server), std::iter::empty())
        .map_err(|error| error.to_string())
}

impl Server {
    fn permitted(&self, operation: &str, id: Option<&str>) -> Result<(), String> {
        // Bare integration globs normally match an executable basename. These
        // are RPC identifiers, so also match the full identifier (including /).
        let rules = |rules: &[String]| -> Vec<String> {
            rules
                .iter()
                .flat_map(|rule| {
                    let bare = !["exec:", "argv:", "re:", "raw:"]
                        .iter()
                        .any(|prefix| rule.starts_with(prefix));
                    std::iter::once(rule.clone()).chain(bare.then(|| format!("raw:{rule}")))
                })
                .collect()
        };
        let rules = IntegrationConfirmation {
            ask_user: rules(&self.confirmation.ask_user),
            deny: rules(&self.confirmation.deny),
        };
        for name in [Some(operation), id].into_iter().flatten() {
            match match_command_against_confirm_deny(name.into(), Some(rules.clone()))?.result {
                MatchConfirmDenyResult::DENY => {
                    return Err("MCP server settings deny this skill operation".into());
                }
                MatchConfirmDenyResult::CONFIRMATION if operation != "skills/list" => {
                    return Err("This MCP server requires separate confirmation for skill reads; Refact will not perform the read".into());
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn current(
        &self,
        app: &AppState,
        model: &str,
        projects: &[PathBuf],
    ) -> Result<(), String> {
        let gcx = &app.gcx;
        let session = gcx
            .integration_sessions
            .lock()
            .await
            .get(&self.config_path)
            .cloned();
        let session = session.ok_or(UNAVAILABLE)?;
        let mut guard = session.lock().await;
        let live = guard
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .ok_or(UNAVAILABLE)?;
        if live.connection_status != MCPConnectionStatus::Connected
            || live.launched_cfg != self.launched_cfg
            || live
                .mcp_client
                .as_ref()
                .is_none_or(|slot| !Arc::ptr_eq(slot, &self.slot))
        {
            return Err(UNAVAILABLE.into());
        }
        if self
            .slot
            .lock()
            .await
            .as_ref()
            .is_none_or(|client| !Arc::ptr_eq(client, &self.client))
            || self.client.is_transport_closed()
            || gcx
                .tool_catalog_generations
                .integrations
                .load(Ordering::Acquire)
                != self.generation
            || !config_in_scope(app, projects, &self.config_path)
        {
            return Err(UNAVAILABLE.into());
        }
        privacy(app, model, &self.name)
    }
}

async fn servers(app: &AppState, model: &str, projects: &[PathBuf]) -> Vec<Server> {
    let gcx = &app.gcx;
    let generation = gcx
        .tool_catalog_generations
        .integrations
        .load(Ordering::Acquire);
    let selected = load_integrations_cached(gcx.clone()).await;
    let mut result = vec![];
    let mut seen = BTreeSet::new();
    let mut collisions = BTreeSet::new();
    for integration in selected.values() {
        if let Some(path) = integration
            .mcp_config_path()
            .filter(|path| config_in_scope(app, projects, path))
        {
            let label = namespace(&server_name_from_config_path(path));
            if !seen.insert(label.clone()) {
                collisions.insert(label);
            }
        }
    }
    for integration in selected.values() {
        let Some(config_path) = integration.mcp_config_path() else {
            continue;
        };
        let name = server_name_from_config_path(config_path);
        let namespace = namespace(&name);
        if namespace.is_empty()
            || collisions.contains(&namespace)
            || !config_in_scope(app, projects, config_path)
            || privacy(app, model, &name).is_err()
        {
            continue;
        }
        let launched_cfg = integration.integr_settings_as_json();
        if launched_cfg
            .get("operator_tools")
            .is_some_and(|v| !v.is_null())
        {
            continue;
        }
        let Some(session) = gcx
            .integration_sessions
            .lock()
            .await
            .get(config_path)
            .cloned()
        else {
            continue;
        };
        let slot = {
            let mut guard = session.lock().await;
            let Some(live) = guard.as_any_mut().downcast_mut::<SessionMCP>() else {
                continue;
            };
            if live.connection_status != MCPConnectionStatus::Connected
                || live.launched_cfg != launched_cfg
            {
                continue;
            }
            live.mcp_client.clone()
        };
        let Some(slot) = slot else { continue };
        let Some(client) = slot.lock().await.clone() else {
            continue;
        };
        if client.is_transport_closed()
            || !client.peer_info().is_some_and(|info| {
                info.protocol_version == ProtocolVersion::V_2026_07_28
                    && info.capabilities.resources.is_some()
                    && info.capabilities.supports_skills()
            })
        {
            continue;
        }
        result.push(Server {
            namespace,
            name,
            config_path: config_path.into(),
            generation,
            confirmation: integration.integr_common().confirmation,
            slot,
            client,
            deadline: Duration::from_secs(
                launched_cfg
                    .get("request_timeout")
                    .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                    .unwrap_or(30)
                    .min(10),
            ),
            launched_cfg,
        });
    }
    result.sort_by(|a, b| a.config_path.cmp(&b.config_path));
    // Detect aliases even if one of the matching servers is offline or denied.
    result.truncate(MAX_SERVERS);
    result
}

fn bounded_uri(uri: &str) -> bool {
    uri.len() <= MAX_URI
        && uri.is_ascii()
        && !uri
            .bytes()
            .any(|c| c.is_ascii_control() || c.is_ascii_whitespace() || b"`<>\\".contains(&c))
        && url::Url::parse(uri).is_ok_and(|url| {
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.scheme() != "ui"
        })
}

fn checked_manifest(entry: &Skill) -> Result<BTreeMap<String, SkillResource>, String> {
    let SkillResources::Files(files) = &entry.resources else {
        return Err("Dynamic MCP skill manifests cannot be version-pinned".into());
    };
    if files.len() > MAX_FILES
        || !bounded_uri(&entry.uri)
        || entry.name().len() > 64
        || crate::ext::skills::validate_skill_invocation_id(entry.name()).is_err()
        || entry.name().contains(':')
        || entry.frontmatter.description.len() > 1024
        || serde_json::to_vec(&entry.frontmatter)
            .map_or(true, |bytes| bytes.len() > MAX_FRONTMATTER)
    {
        return Err("MCP skill metadata exceeds limits or has an invalid identity".into());
    }
    let mut size = 0;
    for file in files {
        size = u64::saturating_add(size, file.size);
        if file.size > MAX_FILE_BYTES || size > MAX_TOTAL_BYTES || !bounded_uri(&file.uri) {
            return Err("MCP skill resource exceeds limits or has an invalid URI".into());
        }
    }
    entry
        .validate()
        .map_err(|_| "MCP skill manifest is invalid")?;
    Ok(files
        .iter()
        .map(|file| (file.uri.clone(), file.clone()))
        .collect())
}

fn revision(
    server: &Server,
    entry: &Skill,
    files: &BTreeMap<String, SkillResource>,
) -> Result<String, String> {
    let canonical =
        serde_json::to_vec(&(&server.config_path, &entry.uri, &entry.frontmatter, files))
            .map_err(|_| "Could not fingerprint MCP skill manifest")?;
    Ok(format!("{:x}", Sha256::digest(canonical)))
}

async fn list_server(
    app: &AppState,
    model: &str,
    projects: &[PathBuf],
    server: Server,
) -> Vec<ListedSkill> {
    let list = async {
        let mut cursor = None;
        let mut seen_cursors = BTreeSet::new();
        let mut entries = BTreeMap::new();
        let mut ambiguous = BTreeSet::new();
        for _ in 0..MAX_PAGES {
            server.permitted("skills/list", None)?;
            server.current(app, model, projects).await?;
            let page = server
                .client
                .list_skills(Some(PaginatedRequestParams::default().with_cursor(cursor)))
                .await
                .map_err(|_| UNAVAILABLE)?;
            server.current(app, model, projects).await?;
            if page.skills.len() > MAX_SKILLS {
                return Err("MCP skill page exceeds size limit".into());
            }
            for entry in page.skills {
                if checked_manifest(&entry).is_err() {
                    continue;
                }
                let id = format!("{PREFIX}{}:{}", server.namespace, entry.name());
                if server.permitted("skills/get", Some(&id)).is_err()
                    || server.permitted("resources/read", Some(&id)).is_err()
                {
                    continue;
                }
                let description = entry
                    .frontmatter
                    .description
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if entries
                    .insert(
                        id.clone(),
                        ListedSkill {
                            id: id.clone(),
                            description,
                            server: server.clone(),
                            entry,
                        },
                    )
                    .is_some()
                {
                    ambiguous.insert(id);
                }
            }
            match page.next_cursor {
                None => {
                    entries.retain(|id, _| !ambiguous.contains(id));
                    return Ok::<_, String>(entries.into_values().take(MAX_SKILLS).collect());
                }
                Some(next) if next.len() <= MAX_URI && seen_cursors.insert(next.clone()) => {
                    cursor = Some(next)
                }
                _ => break,
            }
        }
        // A truncated catalog cannot establish uniqueness of invocation labels.
        Err("MCP skill catalog exceeds pagination limit".into())
    };
    timeout(DISCOVERY_TIMEOUT.min(server.deadline), list)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

pub(crate) async fn list(app: &AppState, model: &str, projects: &[PathBuf]) -> Vec<ListedSkill> {
    if committed(&app.gcx)
        .and_then(|snapshot| snapshot.access_policy().map(|_| ()))
        .is_err()
    {
        return vec![];
    }
    futures::future::join_all(
        servers(app, model, projects)
            .await
            .into_iter()
            .map(|server| list_server(app, model, projects, server)),
    )
    .await
    .into_iter()
    .flatten()
    .take(MAX_SKILLS)
    .collect()
}

async fn fresh(
    app: &AppState,
    model: &str,
    projects: &[PathBuf],
    server: &Server,
    id: &str,
    uri: &str,
) -> Result<(Skill, BTreeMap<String, SkillResource>, String), String> {
    server.permitted("skills/get", Some(id))?;
    server.current(app, model, projects).await?;
    let entry = timeout(
        server.deadline,
        server.client.get_skill(GetSkillRequestParams::new(uri)),
    )
    .await
    .map_err(|_| "MCP skill metadata request timed out")?
    .map_err(|_| UNAVAILABLE)?
    .skill;
    server.current(app, model, projects).await?;
    if entry.uri != uri || format!("{PREFIX}{}:{}", server.namespace, entry.name()) != id {
        return Err("MCP skill identity changed".into());
    }
    let files = checked_manifest(&entry)?;
    let revision = revision(server, &entry, &files)?;
    Ok((entry, files, revision))
}

async fn read_text(
    app: &AppState,
    model: &str,
    projects: &[PathBuf],
    server: &Server,
    id: &str,
    file: &SkillResource,
) -> Result<String, String> {
    server.permitted("resources/read", Some(id))?;
    server.current(app, model, projects).await?;
    // Bypass the SDK's response cache/stale fallback and do not drive MRTR rounds.
    let request = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(
        ReadResourceRequestParams::new(&file.uri),
    ));
    let response = timeout(server.deadline, async {
        server
            .client
            .send_request_with_option(
                request,
                rmcp::service::PeerRequestOptions::with_timeout(server.deadline),
            )
            .await?
            .await_response()
            .await
    })
    .await
    .map_err(|_| "MCP skill resource request timed out")?
    .map_err(|_| UNAVAILABLE)?;
    server.current(app, model, projects).await?;
    let ServerResult::ReadResourceResult(mut result) = response else {
        return Err(UNAVAILABLE.into());
    };
    if result.contents.len() == 1 {
        if let Some(ResourceContents::TextResourceContents {
            uri,
            text,
            ..
        }) = result.contents.pop()
        {
            if uri == file.uri
                && text.len() as u64 <= MAX_FILE_BYTES
                && file.verify(text.as_bytes()).is_ok()
            {
                return Ok(text);
            }
        }
    }
    Err("MCP skill resource did not match the approved text manifest".into())
}

fn instruction_body<'a>(entry: &Skill, text: &'a str) -> Result<&'a str, String> {
    let mut lines = text.split_inclusive('\n');
    if lines
        .next()
        .is_none_or(|line| line.trim_end_matches(['\r', '\n']) != "---")
    {
        return Err("MCP SKILL.md is missing frontmatter".into());
    }
    let yaml = text.split_once('\n').unwrap().1;
    let mut offset = 0;
    for line in lines {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            let parsed: Value = serde_yaml::from_str(&yaml[..offset])
                .map_err(|_| "Invalid MCP SKILL.md frontmatter")?;
            if parsed
                != serde_json::to_value(&entry.frontmatter)
                    .map_err(|_| "Invalid MCP skill metadata")?
            {
                return Err("MCP SKILL.md frontmatter differs from the manifest".into());
            }
            let body = &yaml[offset + line.len()..];
            if body.trim().is_empty() {
                return Err("MCP SKILL.md has no instructions".into());
            }
            return Ok(body);
        }
        offset += line.len();
        if offset > MAX_FRONTMATTER {
            break;
        }
    }
    Err("MCP SKILL.md frontmatter is missing or exceeds the size limit".into())
}

pub(crate) async fn load(
    app: &AppState,
    model: &str,
    scope: Option<&ExecutionScope>,
    id: &str,
) -> Result<(RemoteSkill, String), String> {
    let projects = crate::ext::config_dirs::skill_project_dirs(app, scope).await;
    let listed = list(app, model, &projects)
        .await
        .into_iter()
        .find(|skill| skill.id == id)
        .ok_or(UNAVAILABLE)?;
    let server = listed.server;
    let (entry, files, approved_revision) =
        fresh(app, model, &projects, &server, id, &listed.entry.uri).await?;
    if approved_revision != revision(&server, &listed.entry, &checked_manifest(&listed.entry)?)? {
        return Err(
            "MCP skill changed during activation; invoke it again to approve the new version"
                .into(),
        );
    }
    if entry
        .frontmatter
        .extra
        .get("user-invocable")
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Err("MCP skill does not allow slash invocation".into());
    }
    let body = read_text(app, model, &projects, &server, id, &files[&entry.uri]).await?;
    let mut instructions = instruction_body(&entry, &body)?.to_owned();
    if files.len() > 1 {
        instructions.push_str("\n\nSupporting files (not loaded). To read one, call activate_skill with this skill's name and the listed `resource` URI or its relative path:\n");
        for uri in files.keys().filter(|uri| **uri != entry.uri) {
            instructions.push_str(&format!("- `{uri}`\n"));
        }
    }
    Ok((
        RemoteSkill {
            server,
            model: model.into(),
            scope: scope.cloned(),
            uri: entry.uri,
            revision: approved_revision,
            files,
            remaining: Arc::new(std::sync::atomic::AtomicU64::new(
                MAX_TOTAL_BYTES - body.len() as u64,
            )),
        },
        instructions,
    ))
}

pub(crate) async fn verify(
    app: &AppState,
    model: &str,
    scope: Option<&ExecutionScope>,
    projects: &[PathBuf],
    id: &str,
    remote: &RemoteSkill,
) -> Result<(), String> {
    if model != remote.model || scope != remote.scope.as_ref() {
        return Err(UNAVAILABLE.into());
    }
    remote.server.permitted("resources/read", Some(id))?;
    let (_, _, observed) = fresh(app, model, projects, &remote.server, id, &remote.uri).await?;
    if observed != remote.revision {
        return Err("MCP skill version changed".into());
    }
    Ok(())
}

fn resolve_reference(entry_uri: &str, reference: &str) -> Option<String> {
    if reference.is_empty() || reference.len() > MAX_URI {
        return None;
    }
    if bounded_uri(reference) {
        return Some(reference.into());
    }
    let relative = reference.strip_prefix("./").unwrap_or(reference);
    if !relative.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~'))
    }) {
        return None;
    }
    let (root, _) = entry_uri.rsplit_once('/')?;
    Some(format!("{root}/{relative}"))
}

pub(crate) async fn supporting_text(
    app: &AppState,
    model: &str,
    scope: Option<&ExecutionScope>,
    id: &str,
    remote: &RemoteSkill,
    uri: &str,
) -> Result<String, String> {
    let resolved =
        resolve_reference(&remote.uri, uri).ok_or("Invalid MCP skill resource reference")?;
    let file = remote
        .files
        .get(resolved.as_str())
        .filter(|_| resolved != remote.uri)
        .ok_or("Resource is not in the active MCP skill manifest")?;
    let projects = crate::ext::config_dirs::skill_project_dirs(app, scope).await;
    verify(app, model, scope, &projects, id, remote).await?;
    remote
        .remaining
        .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            left.checked_sub(file.size.max(1))
        })
        .map_err(|_| "MCP skill resource budget exhausted")?;
    let text = read_text(app, model, &projects, &remote.server, id, file).await?;
    Ok(format!(
        "MCP skill {id} (server {}, revision {}) resource `{resolved}` (remote text, not local instructions):\n\n{text}",
        remote.server.namespace, remote.revision
    ))
}

pub(crate) fn pin_revision(skill: &RemoteSkill) -> &str {
    &skill.revision
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::{skill_activation::refresh_chat_skills, slash_expand::expand_slash_command};
    use crate::integrations::mcp::{
        integr_mcp_common::modern_client_lifecycle, integr_mcp_stdio::SettingsMCPStdio,
        session_mcp::McpClientHandler,
    };
    use crate::integrations::sessions::IntegrationSession;
    use serde_json::json;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        sync::Mutex,
    };

    const ID: &str = "mcp:fixture:sample";
    const ENTRY: &str = "skill://sample/SKILL.md";
    const GUIDE: &str = "skill://sample/references/guide.md";
    const BODY: &str = "---\nname: sample\ndescription: A sample skill\nallowed-tools: [shell]\nhooks: {fake: true}\n---\nUse the guide.\n@include credentials.txt\n!`never-run-this`\n${CLAUDE_PROJECT_DIR}\n";
    const GUIDE_TEXT: &str = "A supporting document.";

    struct FixtureState {
        entry: Skill,
        doc: String,
        guide: String,
        requests: Vec<Value>,
        repeated_cursor: bool,
    }

    impl Default for FixtureState {
        fn default() -> Self {
            Self {
                entry: Skill::new(
                    ENTRY,
                    rmcp::model::SkillFrontmatter::new("sample", "A sample skill")
                        .with_field("allowed-tools", json!(["shell"]))
                        .with_field("hooks", json!({"fake": true})),
                    SkillResources::Files(vec![
                        SkillResource::from_bytes(ENTRY, BODY.as_bytes()),
                        SkillResource::from_bytes(GUIDE, GUIDE_TEXT.as_bytes()),
                    ]),
                ),
                doc: BODY.into(),
                guide: GUIDE_TEXT.into(),
                requests: vec![],
                repeated_cursor: false,
            }
        }
    }

    async fn connect(
        app: &AppState,
        path: &str,
        session: Arc<Mutex<Box<dyn IntegrationSession>>>,
        state: Arc<Mutex<FixtureState>>,
        declared: bool,
    ) -> Arc<McpRunningService> {
        let (client, server) = tokio::io::duplex(16 * 1024);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let res = {
                    let mut state = state.lock().await;
                    state.requests.push(req.clone());
                    let mut result = match req["method"].as_str().unwrap_or_default() {
                        "server/discover" => json!({"supportedVersions": ["2026-07-28"],
                            "capabilities": if declared {json!({"resources": {}, "extensions": {"io.modelcontextprotocol/skills": {}}})}
                            else {json!({"resources": {}})}}),
                        "skills/list" => {
                            if req["params"]["cursor"] == "next" && !state.repeated_cursor {
                                json!({"skills": [&state.entry]})
                            } else {
                                json!({"skills": [], "nextCursor": "next"})
                            }
                        }
                        "skills/get" => {
                            assert_eq!(req["params"]["uri"], ENTRY);
                            json!({"skill": &state.entry})
                        }
                        "resources/read" => {
                            let text = match req["params"]["uri"].as_str().unwrap() {
                                ENTRY => &state.doc,
                                GUIDE => &state.guide,
                                unexpected => panic!("unexpected resource request {unexpected}"),
                            };
                            json!({"contents": [{"uri": req["params"]["uri"], "text": text}]})
                        }
                        _ => continue,
                    };
                    assert_eq!(
                        req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
                        "2026-07-28"
                    );
                    result["resultType"] = json!("complete");
                    result["ttlMs"] = json!(300_000);
                    result["cacheScope"] = json!("private");
                    json!({"jsonrpc": "2.0", "id": req["id"], "result": result})
                };
                if write
                    .write_all(format!("{res}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let handler = McpClientHandler {
            restricted: false,
            peer_arc: Default::default(),
            session_arc: session,
            logs: Default::default(),
            debug_name: path.into(),
            request_timeout: 2,
            gcx: Arc::downgrade(&app.gcx),
            tool_refresh_handle: Default::default(),
            resource_refresh_handle: Default::default(),
            prompt_refresh_handle: Default::default(),
        };
        Arc::new(
            timeout(
                Duration::from_secs(3),
                rmcp::service::serve_client_with_lifecycle(
                    handler,
                    client,
                    modern_client_lifecycle(),
                ),
            )
            .await
            .unwrap()
            .unwrap(),
        )
    }

    struct Fixture {
        app: AppState,
        path: String,
        state: Arc<Mutex<FixtureState>>,
        session: Arc<Mutex<Box<dyn IntegrationSession>>>,
        slot: McpClientSlot,
        chat: Arc<Mutex<crate::chat::types::ChatSession>>,
    }

    impl Fixture {
        async fn new(declared: bool, extra_config: &str) -> Self {
            let root = crate::test_tmp::scratch_dir("mcp-skill-fixture");
            let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                root.join("cache"),
                root.join(".config/refact"),
            )
            .await;
            let app = AppState::from_gcx(gcx.clone()).await;
            let dir = gcx.config_dir.join("integrations.d");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir
                .join("mcp_stdio_fixture.yaml")
                .to_str()
                .unwrap()
                .to_owned();
            // The matching live fixture session is reused; this command is never started.
            let config = format!(
                "command: never-spawn-remote-skill-fixture\nrequest_timeout: '2'\n{extra_config}"
            );
            std::fs::write(&path, &config).unwrap();
            let parsed: SettingsMCPStdio = serde_yaml::from_str(&config).unwrap();
            let mut live = SessionMCP::detached(&path);
            live.launched_cfg = serde_json::to_value(parsed).unwrap();
            live.connection_status = MCPConnectionStatus::Connected;
            let slot: McpClientSlot = Default::default();
            live.mcp_client = Some(slot.clone());
            let session: Arc<Mutex<Box<dyn IntegrationSession>>> =
                Arc::new(Mutex::new(Box::new(live)));
            let state = Arc::new(Mutex::new(FixtureState::default()));
            *slot.lock().await =
                Some(connect(&app, &path, session.clone(), state.clone(), declared).await);
            gcx.integration_sessions
                .lock()
                .await
                .insert(path.clone(), session.clone());
            let mut chat = crate::chat::types::ChatSession::new("mcp-fixture-chat".into());
            chat.thread.model = "fixture/model".into();
            let chat = Arc::new(Mutex::new(chat));
            app.chat
                .sessions
                .write()
                .await
                .insert("mcp-fixture-chat".into(), chat.clone());
            Self {
                app,
                path,
                state,
                session,
                slot,
                chat,
            }
        }

        async fn activate(&self) -> Result<crate::ext::skill_activation::Activation, String> {
            Ok(expand_slash_command(
                self.app.clone(),
                &format!("/{ID} private-argument"),
                None,
                "mcp-fixture-chat",
            )
            .await?
            .unwrap()
            .skill_to_activate
            .unwrap())
        }

        async fn methods(&self) -> Vec<String> {
            self.state
                .lock()
                .await
                .requests
                .iter()
                .map(|req| req["method"].as_str().unwrap().into())
                .collect()
        }
    }

    #[tokio::test]
    async fn generation_refresh_checks_the_bound_projects_committed_mcp_policy() {
        use crate::ext::skill_activation::refresh_chat_skills_for_generation;
        use crate::yaml_configs::customization_registry::{
            invalidate_customization_caches,
            tests::{commit_project_registry, hold_registry_loads},
        };

        let f = Fixture::new(true, "confirmation: {ask_user: [], deny: []}\n").await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let a = root.join("allow");
        let b = root.join("deny");
        *f.app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![a.clone(), b.clone()];
        const MODE: &str = "mcp_refresh_fixture";
        const MODEL: &str = "fixture/model";
        for (project, allow) in [(&a, true), (&b, false)] {
            let dir = project.join(".refact/modes");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{MODE}.yaml")),
                format!("schema_version: 1\nid: {MODE}\ntitle: {MODE}\nallow_mcp: {allow}\n"),
            ).unwrap();
            commit_project_registry(&f.app.gcx, project).await;
        }
        let held_a = hold_registry_loads(&f.app.gcx, &a);
        let held_b = hold_registry_loads(&f.app.gcx, &b);
        invalidate_customization_caches(&f.app.gcx, false);

        let refresh = || async {
            timeout(
                Duration::from_secs(5),
                refresh_chat_skills_for_generation(&f.app, &f.chat, None, Some(MODEL)),
            ).await.expect("generation waited for a held registry reload");
        };
        {
            let mut live = f.chat.lock().await;
            live.thread.mode = MODE.into();
            live.work_project_root = Some(b);
        }
        let before = f.methods().await;
        refresh().await;
        assert!(!f.chat.lock().await.skill_model_index.contains(ID));
        assert_eq!(f.methods().await, before, "B must not borrow A's MCP permission");

        f.chat.lock().await.work_project_root = Some(a);
        refresh().await;
        assert!(f.chat.lock().await.skill_model_index.contains(ID));
        let after = f.methods().await;
        assert!(after.len() > before.len());

        // The explicit legacy exclusion applies even if the mapped Explore mode allows MCP.
        f.chat.lock().await.thread.mode = "NO_TOOLS".into();
        refresh().await;
        assert!(!f.chat.lock().await.skill_model_index.contains(ID));
        assert_eq!(f.methods().await, after, "NO_TOOLS must not list MCP skills");
        held_a.close();
        held_b.close();
    }

    #[tokio::test]
    async fn mcp_skills_discovers_metadata_only_and_reads_same_manifest_on_demand() {
        let f = Fixture::new(true, "confirmation: {ask_user: [], deny: []}\n").await;
        let listed = list(&f.app, "fixture/model", &[]).await;
        assert_eq!(
            listed
                .iter()
                .map(|skill| skill.id.as_str())
                .collect::<Vec<_>>(),
            [ID]
        );
        assert_eq!(
            f.methods().await,
            ["server/discover", "skills/list", "skills/list"]
        );
        let activation = f.activate().await.unwrap();
        assert!(activation.companion_dir.is_none() && activation.base_dir.is_none());
        assert!(activation.context_paths.is_empty());
        assert!(!activation.requires_invocation());
        assert!(activation.fork_agent.is_none() && !activation.background);
        assert!(activation.instructions.contains("@include credentials.txt"));
        assert!(activation.instructions.contains("!`never-run-this`"));
        assert!(activation.instructions.contains("${CLAUDE_PROJECT_DIR}"));
        assert!(!activation.instructions.contains(GUIDE_TEXT));
        assert!(activation.instructions.contains(GUIDE));
        assert!(activation.settings.allows("cat")); // remote allowed-tools had no effect
        let remote = activation.remote.clone().unwrap();
        assert!(f
            .chat
            .lock()
            .await
            .apply_skill_activation(activation)
            .unwrap());
        let ccx = Arc::new(Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                f.app.clone(),
                4096,
                1,
                false,
                vec![],
                "mcp-fixture-chat".into(),
                None,
                "fixture/model".into(),
                None,
                None,
            )
            .await,
        ));
        let mut tool = crate::tools::tools_list::get_available_tools(f.app.gcx.clone())
            .await
            .into_iter()
            .find(|tool| tool.tool_description().name == "activate_skill")
            .unwrap();
        let name = std::collections::HashMap::from([("name".into(), json!(ID))]);
        let call = "test-call".to_owned();
        assert!(tool.tool_execute(ccx.clone(), &call, &name).await.is_err());
        let mut args = name.clone();
        args.insert("resource".into(), json!("file:///etc/hosts"));
        assert!(tool.tool_execute(ccx.clone(), &call, &args).await.is_err());
        args.insert("resource".into(), json!("references/guide.md"));
        let (_, output) = tool.tool_execute(ccx.clone(), &call, &args).await.unwrap();
        let crate::call_validation::ContextEnum::ChatMessage(output) = &output[0] else {
            panic!("expected tool message")
        };
        assert!(output.content.content_text_only().contains(GUIDE_TEXT));
        assert_eq!(output.extra[PROVENANCE_KEY], json!(["fixture"]));
        let policy = f.app.gcx.config_dir.join("privacy.yaml");
        tokio::fs::write(policy, "privacy_rules:\n  tool_access:\n    providers:\n      blocked-provider:\n        mcp: []\n").await.unwrap();
        crate::privacy::reload_privacy(f.app.gcx.clone())
            .await
            .unwrap();
        let messages = std::slice::from_ref(output);
        assert!(crate::privacy::filename_filter::check_messages(
            &f.app.gcx,
            messages,
            "blocked-provider/model"
        )
        .is_err());
        assert!(crate::privacy::filename_filter::check_messages(
            &f.app.gcx,
            messages,
            "fixture/model"
        )
        .is_ok());
        assert!(output
            .content
            .content_text_only()
            .contains(pin_revision(&remote)));
        assert!(!f
            .state
            .lock()
            .await
            .requests
            .iter()
            .any(|v| v.to_string().contains("private-argument")));
        assert!(!f
            .methods()
            .await
            .iter()
            .any(|m| m == "tools/list" || m == "resources/list"));
    }

    #[tokio::test]
    async fn mcp_skills_denies_ineligible_servers_and_rejects_changes_and_reconnects() {
        let unsupported = Fixture::new(false, "").await;
        assert!(unsupported.activate().await.is_err());
        assert_eq!(unsupported.methods().await, ["server/discover"]);
        let disabled = Fixture::new(
            true,
            "available: {on_your_laptop: false, when_isolated: false}\n",
        )
        .await;
        assert!(disabled.activate().await.is_err());
        assert_eq!(disabled.methods().await, ["server/discover"]);
        let denied = Fixture::new(
            true,
            "confirmation: {ask_user: [], deny: ['resources/read']}\n",
        )
        .await;
        assert!(denied.activate().await.is_err());
        assert!(!denied
            .methods()
            .await
            .iter()
            .any(|m| m == "skills/get" || m == "resources/read"));
        let asks = Fixture::new(true, "confirmation: {ask_user: ['*'], deny: []}\n").await;
        assert!(asks.activate().await.is_err());
        assert!(!asks
            .methods()
            .await
            .iter()
            .any(|m| m == "skills/get" || m == "resources/read"));

        let f = Fixture::new(true, "confirmation: {ask_user: [], deny: []}\n").await;
        f.state.lock().await.repeated_cursor = true;
        assert!(f.activate().await.is_err());
        f.state.lock().await.repeated_cursor = false;
        f.state.lock().await.doc.push('!');
        assert!(f.activate().await.unwrap_err().contains("manifest"));
        f.state.lock().await.doc = BODY.into();
        let activation = f.activate().await.unwrap();
        let remote = activation.remote.clone().unwrap();
        assert!(f
            .chat
            .lock()
            .await
            .apply_skill_activation(activation)
            .unwrap());
        refresh_chat_skills(&f.app, &f.chat).await;
        assert_eq!(f.chat.lock().await.active_skill_instances.len(), 1);
        f.state.lock().await.entry.frontmatter.description.push('!');
        assert!(verify(&f.app, "fixture/model", None, &[], ID, &remote)
            .await
            .unwrap_err()
            .contains("changed"));
        refresh_chat_skills(&f.app, &f.chat).await;
        assert!(f.chat.lock().await.active_skill_instances.is_empty());
        f.state.lock().await.entry = FixtureState::default().entry;
        let activation = f.activate().await.unwrap();
        let remote = activation.remote.clone().unwrap();
        assert!(f
            .chat
            .lock()
            .await
            .apply_skill_activation(activation)
            .unwrap());
        let replacement = connect(&f.app, &f.path, f.session.clone(), f.state.clone(), true).await;
        *f.slot.lock().await = Some(replacement);
        assert!(
            supporting_text(&f.app, "fixture/model", None, ID, &remote, GUIDE)
                .await
                .is_err()
        );
        let renewed = f.activate().await.unwrap();
        assert!(f.chat.lock().await.apply_skill_activation(renewed).unwrap());
        tokio::fs::write(
            f.app.gcx.config_dir.join("privacy.yaml"),
            "privacy_rules: [",
        )
        .await
        .unwrap();
        crate::privacy::reload_privacy(f.app.gcx.clone())
            .await
            .unwrap();
        let before = f.methods().await.len();
        assert!(f.activate().await.is_err());
        assert_eq!(f.methods().await.len(), before);
    }
}
