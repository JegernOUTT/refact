//! Core tests that need the background-agent runtime or the agent tools of this crate, relocated
//! from `refact-lsp`; each file is named after the core module whose behaviour it tests.
mod coordination_agent_wait_authorization;
mod coordination_deadlock_identity;
mod coordination_deadlock_snapshot;
mod supervision_authority;
mod tasks_dependency_gate_ab_restart;
mod tasks_spawn_gate;
mod tools_task_check_agents;
