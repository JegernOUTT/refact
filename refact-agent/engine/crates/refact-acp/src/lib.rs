//! Refact as an Agent Client Protocol (ACP) agent.
//!
//! An editor starts `refact acp` and speaks ACP over stdio. Every ACP session is an ordinary Refact
//! chat in the user's daemon. This crate holds everything between the two that needs no HTTP: it
//! reads and drives chats through [`backend::Backend`], which `refact-app` implements.
//!
//! See `README.md` for the architecture, the rules and the engine wire contract.

pub mod backend;
pub mod chat;
pub mod client;
pub mod components;
pub mod core;
pub mod engine;
pub mod features;
pub mod ids;
pub mod records;
pub mod update;
pub mod v1;

#[cfg(any(test, feature = "test-support"))]
pub mod testing;

use std::sync::Arc;

use agent_client_protocol::{Agent, ConnectTo, Error};

/// Serves one client until it closes `transport`, then takes back what it lent to its chats. To stop
/// earlier, close the transport: dropping the future skips the clean-up.
pub async fn serve(
    backend: Arc<dyn backend::Backend>,
    open_files: features::OpenFiles,
    transport: impl ConnectTo<Agent> + 'static,
) -> Result<(), Error> {
    let v1 = v1::Server::new(backend, open_files);
    let result = v1.agent().connect_to(transport).await;
    v1.close().await;
    result
}
