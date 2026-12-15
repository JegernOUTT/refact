//! A second HTTP server of a different type must not replace the installed one. The server lives in
//! a process-wide `OnceLock`, so this check has a process of its own.

use std::sync::Arc;

use refact_lsp::global_context::GlobalContext;
use refact_lsp::wiring::server::{install, validate_topic, ServerHooks};
use refact_runtime_api::event_bus::{ErrorCode, TopicKey};

/// Two zero-sized servers, like the real one: an address comparison cannot tell them apart.
struct First;
struct Second;

#[async_trait::async_trait]
impl ServerHooks for First {
    async fn start_event_bus(&self, _gcx: &Arc<GlobalContext>) {}

    fn validate_topic(&self, _key: &TopicKey) -> Result<(), ErrorCode> {
        Err(ErrorCode::InvalidScope)
    }
}

#[async_trait::async_trait]
impl ServerHooks for Second {
    async fn start_event_bus(&self, _gcx: &Arc<GlobalContext>) {}

    fn validate_topic(&self, _key: &TopicKey) -> Result<(), ErrorCode> {
        Ok(())
    }
}

static FIRST: First = First;
static SECOND: Second = Second;

#[test]
fn installing_a_server_of_another_type_panics_and_keeps_the_first() {
    install(&FIRST);
    install(&FIRST);
    let refused = std::panic::catch_unwind(|| install(&SECOND))
        .expect_err("a server of another type must be refused");
    let message = refused
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains("a different HTTP server is already installed"),
        "{message}"
    );
    let key = TopicKey {
        topic: refact_runtime_api::event_bus::Topic::WorkOverview,
        scope: refact_runtime_api::event_bus::Scope::project("local"),
    };
    // The guarded seam answers with the first server's validation.
    assert_eq!(validate_topic(&key), Err(ErrorCode::InvalidScope));
}
