//! Hook drafts (moved from the engine's `buddy::resources::hooks`).

use serde::{Deserialize, Serialize};

use crate::operator_types::ProjectIdentity;

#[derive(Clone, Serialize, Deserialize)]
pub struct HookDraft {
    pub project: ProjectIdentity,
    pub event: refact_ext::hooks::HookEvent,
    pub command: String,
    pub command_reference: String,
    pub matcher: String,
    pub timeout_seconds: u64,
    pub tool_access_scope: Vec<String>,
}
