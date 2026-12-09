//! MCP integration drafts (moved from the engine's `buddy::resources::integrations`).

use serde::{Deserialize, Serialize};

use crate::operator_types::ProjectIdentity;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpEndpoint {
    Stdio {
        command: String,
        args: Vec<String>,
        command_reference: String,
    },
    Http {
        url: String,
        credential_references: Vec<String>,
    },
}
#[derive(Clone, Serialize, Deserialize)]
pub struct McpDraft {
    pub project: ProjectIdentity,
    pub instance_id: String,
    pub endpoint: McpEndpoint,
    pub tool_access_scope: Vec<String>,
}
