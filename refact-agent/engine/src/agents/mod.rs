//! Background agents' state and the parts of their runtime that core's own code calls: the records
//! (`types`, `registry`, `storage` from `refact-agents-core`), seal checks, the execution registry,
//! tool authority, approvals, launch specs, spawn requests and owners, and record updates. The
//! runtime that launches, runs, monitors, pauses and waits for agents lives in `refact-agents-rt`,
//! which re-exports these modules under its own `agents` module; core reaches the runtime only
//! through `crate::wiring::agents`.

pub mod approval;
pub mod approval_target;
pub mod command_approval;
pub mod compression_context;
pub mod delivery;
pub mod execution;
pub mod handoff;
pub mod launch_spec;
pub mod path_scope;
pub mod profile;
pub mod push;
pub mod roster;
pub mod seal;
pub mod spawn_owners;
pub mod spawn_request;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixtures;
pub mod tool_authority;
pub mod updates;

pub use refact_agents_core::{registry, storage, types};

#[cfg(test)]
mod seal_lookup_tests;
