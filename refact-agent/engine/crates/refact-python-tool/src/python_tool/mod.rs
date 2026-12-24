//! The Python tool runtime: nested dispatch, engine functions, LLM helpers, run rendering and
//! skill-tool execution. The state it works on (workspaces, kernel sessions, approvals, the
//! catalog binding, skill-tool grants) is core's `refact_lsp::python_tool`, re-exported here so
//! `crate::python_tool::…` paths reach both.
pub use refact_lsp::python_tool::*;

mod automation;
pub mod dispatcher;
pub mod engine_fns;
pub mod envelope;
pub mod git;
pub mod hints;
#[cfg(test)]
mod lent_skill_tests;
#[cfg(test)]
mod linked_edit_tests;
pub mod llm;
#[cfg(test)]
mod llm_tests;
pub mod skill_tools;
mod vision;
pub use dispatcher::{CallSink, NestedDispatchConfig, NestedDispatcher, NestedOutcome};

#[cfg(test)]
mod catalog_binding_tests;
pub mod render;

pub mod run_output;

#[cfg(test)]
mod e2e_tests;
