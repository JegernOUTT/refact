#[cfg(unix)]
mod acp_setup;
mod acp_wire;
mod browser_common;
mod browser_differentiators;
mod browser_e2e;
mod buddy_operator;
mod buddy_operator_common;
mod buddy_operator_soak;
mod daemon_e2e;
mod daemon_multiuser_compat;
#[path = "e2e_helpers/mod.rs"]
mod e2e_helpers;
mod mcp_auth_e2e;
mod mcp_stdio_e2e;
mod python_worker;
mod test_bitbucket_integration;
mod test_tasks_storage;
