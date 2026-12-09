//! The agent and task-board tools, moved out of `refact-lsp`: restarting and merging task-board
//! agents, A/B variants, waiting for task agents, and the background-agent and peer-messaging
//! tools. Core's tools are re-exported here, so the moved code and the crates above keep their
//! `crate::tools::...` paths; `refact-tools`' builtin factory builds these tools from here.

pub use refact_lsp::tools::*;

#[cfg(test)]
mod merge_agent_force_stop_tests;
#[cfg(test)]
mod merge_agent_legacy_conflict_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod merge_agent_target_checkout_fixture;
#[cfg(test)]
mod merge_agent_target_checkout_tests;
#[cfg(test)]
mod restart_capture_followup_tests;
#[cfg(test)]
mod restart_fresh_diff_tests;

pub mod tool_agent_interact;
pub mod tool_background_agents;
pub mod tool_spawn_ab;
pub mod tool_task_merge_agent;
pub mod tool_task_restart_agent;
pub(crate) mod tool_task_wait_for_agents;

/// This crate's tool named `name`, built for the catalog at `config_path`, the way the builtin
/// factory builds it; for the tool catalog of this crate's tests.
#[cfg(test)]
pub(crate) fn agent_tool_named(
    name: &'static str,
    config_path: &str,
) -> Option<Box<dyn tools_description::Tool + Send>> {
    let config_path = config_path.to_string();
    let tools: Vec<Box<dyn tools_description::Tool + Send>> = vec![
        Box::new(tool_spawn_ab::ToolSpawnAb::new()),
        Box::new(tool_spawn_ab::ToolPickAbWinner::new()),
        Box::new(tool_task_merge_agent::ToolTaskMergeAgent::new()),
        Box::new(tool_task_restart_agent::ToolTaskRestartAgent::new()),
        Box::new(tool_agent_interact::ToolAgentsOverview {
            config_path: config_path.clone(),
        }),
        Box::new(tool_agent_interact::ToolAgentMessage {
            config_path: config_path.clone(),
        }),
        Box::new(tool_agent_interact::ToolAgentPeerGrant {
            config_path: config_path.clone(),
        }),
        Box::new(tool_agent_interact::ToolProgressReport {
            config_path: config_path.clone(),
        }),
        Box::new(tool_agent_interact::ToolAgentMailbox {
            config_path: config_path.clone(),
        }),
        Box::new(tool_background_agents::ToolAgentList {
            config_path: config_path.clone(),
        }),
        Box::new(tool_background_agents::ToolAgentStatus {
            config_path: config_path.clone(),
        }),
        Box::new(tool_background_agents::ToolAgentResult {
            config_path: config_path.clone(),
        }),
        Box::new(tool_background_agents::ToolAgentLifecycle {
            config_path: config_path.clone(),
        }),
        Box::new(tool_background_agents::ToolAgentCancel {
            config_path,
        }),
    ];
    tools
        .into_iter()
        .find(|tool| tool.tool_description().name == name)
}
