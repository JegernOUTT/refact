//! Core half of the event bus: the in-memory hub, topic keys, change signals and the publish
//! helpers that core code calls. Topic producers, the broker and the HTTP surface stay in
//! `crate::event_bus`, which re-exports these items under their old paths.

use std::future::Future;

use parking_lot::Mutex;
use refact_runtime_api::event_bus::{Identity, Scope, Topic, TopicKey};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;

use crate::chat::types::ChatSession;
use crate::global_context::{CommandLine, GlobalContext};

pub mod hub;
pub(crate) mod keyed;
pub(crate) mod metadata;
pub(crate) mod notifications;
pub(crate) mod oauth_attempts;
pub(crate) mod provider_quota;
pub(crate) mod signals;

pub const BROKER_SECRET_ENV: &str = "REFACT_DAEMON_BROKER_SECRET";
#[cfg(any(test, feature = "test-support"))]
pub const TEST_BROKER_SECRET: &str =
    "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
static BROKER_SECRET: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Test hook for in-process brokers in other crates: pins the broker secret to
/// `TEST_BROKER_SECRET`. Panics if the secret was already captured from the environment.
#[cfg(feature = "test-support")]
pub fn install_test_broker_secret() {
    let installed = BROKER_SECRET.get_or_init(|| Some(TEST_BROKER_SECRET.to_owned()));
    assert_eq!(
        installed.as_deref(),
        Some(TEST_BROKER_SECRET),
        "broker secret was captured before the test hook ran"
    );
}

#[cfg(not(test))]
fn read_broker_secret() -> Option<String> {
    let secret = std::env::var(BROKER_SECRET_ENV).ok();
    std::env::remove_var(BROKER_SECRET_ENV);
    secret
}

#[cfg(test)]
fn read_broker_secret() -> Option<String> {
    Some(TEST_BROKER_SECRET.to_owned())
}

/// Takes the supervised-worker broker secret out of the environment once, before any child
/// process can inherit it.
pub(crate) fn capture_broker_secret() {
    BROKER_SECRET.get_or_init(|| {
        read_broker_secret()
            .filter(|secret| secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()))
    });
}

pub(crate) fn broker_authorized(bearer: &str) -> bool {
    capture_broker_secret();
    BROKER_SECRET
        .get()
        .and_then(Option::as_deref)
        .is_some_and(|secret| crate::host::auth_tokens::token_matches(bearer, secret))
}

pub(crate) fn instance_id(cmdline: &CommandLine) -> String {
    capture_broker_secret();
    if cmdline.project_id.is_empty() || cmdline.ping_message.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        format!("{:x}", Sha256::digest(cmdline.ping_message.as_bytes()))
    }
}

pub(crate) fn project_id(gcx: &GlobalContext) -> &str {
    if gcx.cmdline.project_id.is_empty() {
        "local"
    } else {
        &gcx.cmdline.project_id
    }
}

pub(crate) fn identity(gcx: &GlobalContext) -> Identity {
    Identity::Worker {
        instance_id: gcx.event_bus_instance_id.clone(),
        project_id: project_id(gcx).into(),
    }
}

pub(crate) fn project_key(gcx: &GlobalContext, topic: Topic) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::project(project_id(gcx)),
    }
}

pub(crate) fn chat_key(gcx: &GlobalContext, topic: Topic, chat_id: &str) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::Project {
            project_id: project_id(gcx).into(),
            chat_id: Some(chat_id.into()),
            resource_id: None,
            variant: None,
        },
    }
}

pub(crate) fn is_visible(session: &ChatSession, project_dirs: &[std::path::PathBuf]) -> bool {
    !session.closed && in_project(session, project_dirs)
}

pub(crate) fn in_project(session: &ChatSession, project_dirs: &[std::path::PathBuf]) -> bool {
    match &session.work_project_root {
        Some(root) => project_dirs.iter().any(|dir| dir == root),
        None => project_dirs.is_empty() && session.thread.task_meta.is_none(),
    }
}

#[derive(Default)]
pub(crate) struct BuddyBusTasks {
    tasks: Mutex<JoinSet<()>>,
}

impl BuddyBusTasks {
    pub(crate) fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.tasks.lock().spawn(future);
    }
}
