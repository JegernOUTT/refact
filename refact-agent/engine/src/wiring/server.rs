//! The HTTP server seam.
//!
//! refact-server owns the engine's HTTP API, its event-bus topic producers, the LSP server and the
//! engine entry points (`refact_server::run_with_cmdline`, `run_foreground_workspace`). Core keeps
//! the router assembly (`crate::http::routers`), the event bus's hub and key validation and the
//! topics other subsystems own. `refact_server::install()` registers the server's routes through
//! `crate::wiring::http` and its event-bus half here; every binary calls it before starting the
//! engine, and `run_engine` refuses to start without it ([`require_installed`]).
//!
//! Without the server core cannot serve: building the v1 router, starting the event bus or
//! validating one of the server's topic keys outside test mode panics with [`SERVER_NOT_INSTALLED`]
//! ([`super::uninstalled_fallback`]), so an embedder that skips refact-server notices at once.
//! Tests (test mode) without the server assemble only the routes and topics of the crates they
//! installed, and the keys of the server's topics are unsupported there.

use std::any::TypeId;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use refact_runtime_api::event_bus::{ErrorCode, TopicKey};

use crate::global_context::GlobalContext;

/// Why core refuses to serve without the server.
pub const SERVER_NOT_INSTALLED: &str = "refusing to start: the HTTP server is not installed; call \
    refact_server::install() before starting the engine";

/// What the server provides to core.
#[async_trait]
pub trait ServerHooks: Send + Sync + 'static {
    /// Starts every topic producer of the event bus: the server's and the ones core keeps. Core's
    /// guarded `event_bus::start` calls it once per context, after claiming the context's start.
    async fn start_event_bus(&self, gcx: &Arc<GlobalContext>);

    /// Validates the key of a topic the server owns (the exec and voice device topics and the
    /// work, workspace, insight and review state topics).
    fn validate_topic(&self, key: &TopicKey) -> Result<(), ErrorCode>;
}

/// The installed server and the type that implements it.
static HOOKS: OnceLock<(TypeId, &'static dyn ServerHooks)> = OnceLock::new();

/// Installs the server. Installing a server of the same type again does nothing; a server of a
/// different type is a wiring bug and panics.
pub fn install<H: ServerHooks>(hooks: &'static H) {
    let hooks: &'static dyn ServerHooks = hooks;
    let (installed, _) = *HOOKS.get_or_init(|| (TypeId::of::<H>(), hooks));
    assert!(
        installed == TypeId::of::<H>(),
        "a different HTTP server is already installed; refusing {}",
        std::any::type_name::<H>()
    );
}

/// The installed server, if any. Crate-private: outside core the server is reached only through
/// the guarded entry points (`crate::event_bus::start`, [`validate_topic`], [`require_installed`]),
/// so nothing starts its topic producers past the start's claim (refact-server's doc tests check
/// that an embedder cannot call this).
pub(crate) fn hooks() -> Option<&'static dyn ServerHooks> {
    HOOKS.get().map(|(_, hooks)| *hooks)
}

/// Fails unless the server is installed.
pub fn require_installed() -> Result<(), String> {
    match hooks() {
        Some(_) => Ok(()),
        None => Err(SERVER_NOT_INSTALLED.into()),
    }
}

/// Validates the key of one of the server's topics; without the server (only in test mode, see
/// [`super::uninstalled_fallback`]) they are unsupported.
pub fn validate_topic(key: &TopicKey) -> Result<(), ErrorCode> {
    match hooks() {
        Some(server) => server.validate_topic(key),
        None => {
            super::uninstalled_fallback("server", SERVER_NOT_INSTALLED);
            Err(ErrorCode::UnsupportedTopic)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_runtime_api::event_bus::{Scope, ScopeKind, Topic};

    // Core's tests never install the server: it lives in a crate above this one.

    #[test]
    fn startup_check_names_the_missing_install() {
        let error = require_installed().unwrap_err();
        assert!(error.contains("refact_server::install()"), "{error}");
        assert!(crate::wiring::require_installed()
            .unwrap_err()
            .contains(&error));
    }

    #[test]
    fn server_topics_are_unsupported_without_the_server() {
        // A key with a valid scope for each topic, so only the missing server refuses it.
        let key = |topic: Topic| TopicKey {
            topic,
            scope: Scope::Project {
                project_id: "local".into(),
                chat_id: None,
                resource_id: matches!(topic.scope_kind(), ScopeKind::Resource).then(|| "r1".into()),
                variant: None,
            },
        };
        for topic in [Topic::ExecList, Topic::WorkOverview, Topic::ReviewStatus] {
            assert_eq!(
                validate_topic(&key(topic)),
                Err(ErrorCode::UnsupportedTopic)
            );
            assert_eq!(
                crate::event_bus::validate_project_key(&key(topic), "local"),
                Err(ErrorCode::UnsupportedTopic)
            );
        }
        // The topics core keeps still validate.
        assert_eq!(
            crate::event_bus::validate_project_key(&key(Topic::BuddyState), "local"),
            Ok(())
        );
    }
}
