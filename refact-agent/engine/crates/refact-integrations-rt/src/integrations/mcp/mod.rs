#[expect(
    deprecated,
    reason = "MCP SEP-2577 deprecates roots without a replacement; servers still ask for them"
)]
mod chat_lease_server;
pub(crate) mod chat_leases;
pub mod event_state;
mod ide_commands;
pub mod integr_mcp_common;
pub mod integr_mcp_http;
pub mod integr_mcp_sse;
pub mod integr_mcp_stdio;
pub mod litellm_transport;
pub mod management;
pub mod mcp_auth;
pub mod mcp_metrics;
pub mod mcp_naming;
pub mod mcp_path_resolution;
pub mod mcp_prompts;
pub mod mcp_resources;
#[expect(
    deprecated,
    reason = "MCP SEP-2577 deprecates sampling, roots and logging without a replacement; the client keeps serving servers that use them"
)]
pub mod mcp_sampling;
pub mod mcp_skills;
pub mod mcp_sse_transport;
mod oauth_token_store;
pub mod redaction;
pub mod session_mcp;
pub mod tool_mcp;

pub mod mcp_interactions;
