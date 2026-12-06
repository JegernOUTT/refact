//! Durable metadata on a generated, provider-visible Skill update.

use refact_core::chat_types::ChatMessage;

pub const MARKER: &str = "skill_activation_update";
pub const SNAPSHOT: &str = "skill_snapshot";
pub const PRIVATE_SNAPSHOT: &str = "refact_temporary_skill_context";
pub const NOTICE_FACTS: &str = "skill_notice_facts";
pub const MCP_PROVENANCE: &str = "mcp_skill_servers";

pub fn is_skill_update(message: &ChatMessage) -> bool {
    message.role == "cd_instruction" && message.tool_call_id == MARKER
}
