//! Chat collaboration: message-anchored discussions, reactions, decisions,
//! collaborative questions, assignments, presence, a personal inbox and
//! thread runs, kept outside the main conversation and its model queue.
//!
//! * [`store`] owns the durable project-scoped state and orchestrates every
//!   command ([`snapshot`], [`command`], [`inbox`], [`locked`], [`update_run`]).
//! * [`history`] locks anchored messages against rewrites.
//! * [`runner`] executes Asks and returns answers to their thread.
//! * [`directory`] lists and addresses project agents.
//! * [`workflow`] runs decisions, questions and assignments.
//! * [`notices`] tells a chat's model about reactions.
//! * [`http`] serves the authorized routes.
//! * [`published`] serves artifacts referenced from discussions.

pub mod directory;
pub mod history;
pub mod http;
pub mod notices;
pub mod published;
pub mod runner;
pub mod store;
pub mod types;
pub mod workflow;

pub use store::{
    command, inbox, locked, open_runs, run, run_request, snapshot, subscribe, update_run, Change,
    PRESENCE_TTL_MS, TYPING_TTL_MS,
};
pub use types::*;
