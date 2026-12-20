//! Computer Use: the user starts one desktop session per chat and the Python
//! `desktop` facade drives it through [`Desktop::execute`].
//!
//! [`controller`] owns the chat-bound worker processes and the physical-input slot;
//! `semantic` turns facade operations into raw driver calls and keeps receipts.
//! `raw` errors read `<code>: <text>` with the controller codes `desktop_off`,
//! `unavailable`, `not_dispatched`, `effect_unknown`, `timeout`, `protocol` and
//! `invalid_request`, the worker's own failure codes, and driver refusal codes.

pub mod controller;
pub mod semantic;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Command-line role that runs the desktop worker inside the engine image.
pub const WORKER_ARG: &str = "--desktop-worker";

static INSTALLED: AtomicBool = AtomicBool::new(false);

/// How long turning Computer Use off waits for held buttons to be released.
const STOP_RELEASE_LIMIT: Duration = Duration::from_secs(3);

/// Marks this executable as able to host the desktop worker. Executables that
/// link the desktop driver call it at startup.
pub fn install() {
    INSTALLED.store(true, Ordering::Release);
}

pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// The Computer Use sessions of one engine.
#[derive(Default)]
pub struct Desktop {
    controller: controller::Controller,
}

impl Desktop {
    #[cfg(test)]
    pub(crate) fn with_controller(controller: controller::Controller) -> Self {
        Self {
            controller,
        }
    }

    /// Turns Computer Use on for the chat once its desktop worker is ready.
    pub async fn start(&self, chat_id: &str) -> Result<(), String> {
        self.controller.start(chat_id).await
    }

    /// Turns Computer Use off for the chat after releasing mouse buttons that a
    /// script still holds. A worker too busy to release them in time does so
    /// itself when its input closes.
    pub async fn stop(&self, chat_id: &str) {
        let (epoch, receipts) = self.controller.operation(chat_id);
        if epoch.is_some() {
            let release = semantic::release_for_session(self, chat_id, epoch, &receipts);
            match tokio::time::timeout(STOP_RELEASE_LIMIT, release).await {
                Ok(released) if !released.is_empty() => {
                    tracing::info!(chat_id, "released held desktop input: {released:?}");
                }
                Ok(_) => {}
                Err(_) => tracing::warn!(
                    chat_id,
                    "held desktop input was not released within {STOP_RELEASE_LIMIT:?}"
                ),
            }
        }
        self.controller
            .stop_session(chat_id, epoch, "Computer Use was turned off for this chat")
            .await;
    }

    /// Ends the chat's session when the chat goes away, without waiting. The
    /// worker releases input it still holds when its input closes.
    pub fn end_chat(&self, chat_id: &str) {
        self.controller.end(chat_id, "the chat ended");
    }

    pub fn is_enabled(&self, chat_id: &str) -> bool {
        self.controller.is_enabled(chat_id)
    }

    /// Cancelled when the chat's current Computer Use session ends: turned off,
    /// chat ended or start failed. A later session gets a new token.
    pub fn session_token(&self, chat_id: &str) -> Option<CancellationToken> {
        self.controller.session_token(chat_id)
    }

    /// Distinguishes the chat's current Computer Use session from earlier and
    /// later ones; unique within this engine.
    pub fn session_epoch(&self, chat_id: &str) -> Option<u64> {
        self.controller.epoch(chat_id)
    }

    /// Keeps the display's physical input for the chat across operations, such
    /// as a mouse press and its release or a clipboard read and write. Other
    /// chats and engines on the same display wait until [`Desktop::release_input`],
    /// the end of the session, or 30 s of inactivity if no key or button was pressed.
    pub async fn hold_input(&self, chat_id: &str) -> Result<(), String> {
        self.controller.hold_input(chat_id).await
    }

    /// Gives up input held by [`Desktop::hold_input`]; returns whether it was held.
    pub fn release_input(&self, chat_id: &str) -> bool {
        self.controller.release_input(chat_id)
    }

    /// `{enabled, available, reason?}`; starts nothing and waits for nothing.
    pub async fn status(&self, chat_id: &str) -> Value {
        self.controller.status(chat_id)
    }

    /// Runs one desktop worker operation for the chat.
    pub async fn raw(&self, chat_id: &str, op: &str, args: Value) -> Result<Value, String> {
        self.controller
            .raw(chat_id, op, args, controller::DEFAULT_DEADLINE)
            .await
    }

    /// Like [`Desktop::raw`], but a written request still unanswered after
    /// `deadline` restarts the worker. Bound a caller's own wait with
    /// `tokio::time::timeout` around [`Desktop::raw`] instead.
    pub async fn raw_with_deadline(
        &self,
        chat_id: &str,
        op: &str,
        args: Value,
        deadline: Duration,
    ) -> Result<Value, String> {
        self.controller.raw(chat_id, op, args, deadline).await
    }

    /// Runs a `desktop` facade operation for the chat.
    pub async fn execute(&self, chat_id: &str, op: &str, args: Value) -> Result<Value, String> {
        semantic::execute(self, chat_id, op, args).await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::controller::testing::FakeLauncher;
    use super::controller::{Controller, Tuning};
    use super::*;

    #[tokio::test]
    async fn each_chat_has_its_own_user_started_session() {
        let (launcher, mut remotes) = FakeLauncher::new();
        let desktop =
            Desktop::with_controller(Controller::new(launcher.clone(), Tuning::default()));
        assert_eq!(
            desktop.status("a").await,
            json!({"enabled": false, "available": true})
        );
        desktop.start("a").await.unwrap();
        assert!(desktop.is_enabled("a"));
        assert!(!desktop.is_enabled("b"));
        let mut worker = remotes.recv().await.unwrap();
        let (result, ()) = tokio::join!(desktop.raw("a", "ping", Value::Null), async {
            let request = worker.request().await;
            assert_eq!(request["args"], json!({}));
            worker.reply(json!({
                "id": request["id"],
                "ok": true,
                "data": {"protocol": 1, "available": true},
                "images": [],
            }));
        });
        assert_eq!(result, Ok(json!({"protocol": 1, "available": true})));
        let other = desktop.raw("b", "ping", json!({})).await.unwrap_err();
        assert!(other.starts_with("desktop_off: "), "{other}");
        desktop.end_chat("a");
        assert!(!desktop.is_enabled("a"));
        let ended = desktop.raw("a", "ping", json!({})).await.unwrap_err();
        assert!(ended.starts_with("desktop_off: "), "{ended}");
        assert_eq!(launcher.launches(), 1);
        assert_eq!(WORKER_ARG, "--desktop-worker");
    }
}
