//! MCP skills as core sees them: the skill id format, which chats and modes may use remote
//! skills, and an opaque handle for an activated remote skill. Discovering, loading, verifying
//! and reading remote skills runs in the integrations runtime; the functions here forward to it
//! (see [`super::IntegrationsRuntime`]). Without an installed runtime no remote skill is listed (in
//! a test context only; elsewhere listing panics) and loading one fails with
//! [`super::INTEGRATIONS_NOT_INSTALLED`].

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use crate::app_state::AppState;
use crate::worktrees::scope::ExecutionScope;

pub const PREFIX: &str = "mcp:";
pub use refact_chat_api::skill_notice::MCP_PROVENANCE as PROVENANCE_KEY;
pub fn is_id(id: &str) -> bool {
    id.strip_prefix(PREFIX)
        .is_some_and(|rest| rest.contains(':'))
}
pub async fn mode_allowed(app: &AppState, mode: &str, model: &str) -> bool {
    use crate::yaml_configs::customization_registry::{get_mode_config, map_legacy_mode_to_id};
    !mode.eq_ignore_ascii_case("NO_TOOLS")
        && get_mode_config(app.gcx.clone(), map_legacy_mode_to_id(mode), Some(model))
            .await
            .is_some_and(|config| config.allow_mcp)
}

/// Generation uses the chat's committed mode, without waiting for a customization reload.
pub async fn mode_allowed_in_scope(
    app: &AppState,
    mode: &str,
    model: &str,
    scope: &crate::yaml_configs::mode_scope::ModeScope,
) -> bool {
    !mode.eq_ignore_ascii_case("NO_TOOLS")
        && crate::yaml_configs::mode_scope::committed_mode_config(
            &app.gcx,
            scope,
            mode,
            Some(model),
        )
        .await
        .is_some_and(|config| config.allow_mcp)
}

pub fn eligible(thread: &refact_chat_api::ThreadParams) -> bool {
    thread.parent_id.is_none()
        && thread.buddy_meta.is_none()
        && thread.task_meta.is_none()
        && !thread.autonomous_no_confirm
}

/// A skill a connected MCP server lists: metadata only.
#[derive(Clone, Debug)]
pub struct ListedSkill {
    pub id: String,
    pub description: String,
    server_name: String,
    user_invocable: bool,
}

impl ListedSkill {
    pub fn new(id: String, description: String, server_name: String, user_invocable: bool) -> Self {
        Self {
            id,
            description,
            server_name,
            user_invocable,
        }
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn user_invocable(&self) -> bool {
        self.user_invocable
    }
}

/// The runtime's state for one activated remote skill.
pub trait RemoteSkillHandle: std::fmt::Debug + Send + Sync + 'static {
    fn as_any(&self) -> &dyn Any;
    /// Whether `other` is the same activation (not merely the same binding).
    fn same_activation(&self, other: &dyn RemoteSkillHandle) -> bool;
    /// Whether `other` is bound to the same revision, model, scope and server connection.
    fn same_binding(&self, other: &dyn RemoteSkillHandle) -> bool;
    fn server_name(&self) -> &str;
    /// The server namespace and the skill's manifest URI.
    fn provenance(&self) -> (&str, &str);
    /// The approved revision the chat's pin records.
    fn pin_revision(&self) -> &str;
}

/// An activated remote MCP skill, as a chat's active skills hold it. Clones share the activation.
#[derive(Clone)]
pub struct RemoteSkill(Arc<dyn RemoteSkillHandle>);

impl std::fmt::Debug for RemoteSkill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl RemoteSkill {
    pub fn new(handle: impl RemoteSkillHandle) -> Self {
        Self(Arc::new(handle))
    }

    /// The runtime's own state behind this handle.
    pub fn downcast_ref<T: RemoteSkillHandle>(&self) -> Option<&T> {
        self.0.as_any().downcast_ref()
    }

    pub fn same_activation(&self, other: &Self) -> bool {
        self.0.same_activation(other.0.as_ref())
    }

    pub fn same_binding(&self, other: &Self) -> bool {
        self.0.same_binding(other.0.as_ref())
    }

    pub fn server_name(&self) -> &str {
        self.0.server_name()
    }

    pub fn provenance(&self) -> (&str, &str) {
        self.0.provenance()
    }
}

pub fn pin_revision(skill: &RemoteSkill) -> &str {
    skill.0.pin_revision()
}

pub async fn list(app: &AppState, model: &str, projects: &[PathBuf]) -> Vec<ListedSkill> {
    match super::runtime() {
        Some(runtime) => runtime.list_mcp_skills(app, model, projects).await,
        None => {
            super::uninstalled_fallback();
            Vec::new()
        }
    }
}

pub async fn load(
    app: &AppState,
    model: &str,
    scope: Option<&ExecutionScope>,
    id: &str,
) -> Result<(RemoteSkill, String), String> {
    match super::runtime() {
        Some(runtime) => runtime.load_mcp_skill(app, model, scope, id).await,
        None => Err(super::INTEGRATIONS_NOT_INSTALLED.into()),
    }
}

pub async fn verify(
    app: &AppState,
    model: &str,
    scope: Option<&ExecutionScope>,
    projects: &[PathBuf],
    id: &str,
    remote: &RemoteSkill,
) -> Result<(), String> {
    match super::runtime() {
        Some(runtime) => {
            runtime
                .verify_mcp_skill(app, model, scope, projects, id, remote)
                .await
        }
        None => Err(super::INTEGRATIONS_NOT_INSTALLED.into()),
    }
}

pub async fn supporting_text(
    app: &AppState,
    model: &str,
    scope: Option<&ExecutionScope>,
    id: &str,
    remote: &RemoteSkill,
    uri: &str,
) -> Result<String, String> {
    match super::runtime() {
        Some(runtime) => {
            runtime
                .mcp_skill_supporting_text(app, model, scope, id, remote, uri)
                .await
        }
        None => Err(super::INTEGRATIONS_NOT_INSTALLED.into()),
    }
}
