use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::Mutex;

use crate::app_state::AppState;
use crate::coordination::reconcile::GoalRunAuthority;

use super::types::ChatSession;

static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(1);

pub(crate) struct GoalExecution {
    pub(super) authority: Arc<GoalRunAuthority>,
    pub(super) owner: Weak<Mutex<ChatSession>>,
    pub(super) origin: Arc<AtomicBool>,
    /// Tells this attempt apart in memory, e.g. on a notice it queued.
    id: u64,
}

impl GoalExecution {
    pub(crate) fn capture(
        authority: Arc<GoalRunAuthority>,
        owner: &Arc<Mutex<ChatSession>>,
        live: &ChatSession,
    ) -> Option<Self> {
        let pin = Self {
            authority,
            owner: Arc::downgrade(owner),
            origin: live.execution_abort.clone(),
            id: NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed),
        };
        pin.matches(live).then_some(pin)
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) async fn with_live<T>(
        &self,
        app: &AppState,
        apply: impl FnOnce(&mut ChatSession) -> T,
    ) -> Option<T> {
        self.apply_live(app, true, apply).await
    }

    /// Like `with_live` once the caller checked this attempt's authority without the session
    /// lock: under the lock the session is checked in memory only, so no store I/O holds it.
    pub(crate) async fn with_live_in_memory<T>(
        &self,
        app: &AppState,
        apply: impl FnOnce(&mut ChatSession) -> T,
    ) -> Option<T> {
        self.apply_live(app, false, apply).await
    }

    async fn apply_live<T>(
        &self,
        app: &AppState,
        check_store: bool,
        apply: impl FnOnce(&mut ChatSession) -> T,
    ) -> Option<T> {
        let owner = self.owner.upgrade()?;
        let sessions = &app.chat.sessions;
        loop {
            let mut live = owner.lock().await;
            if app.gcx.shutdown.is_cancelled() || !self.matches(&live) {
                return None;
            }
            if check_store {
                if let Err(error) = self.authority.validate().await {
                    tracing::debug!(%error, "durable goal execution boundary refused");
                    return None;
                }
            }
            let registered = match sessions.try_read() {
                Ok(registered) => registered,
                Err(_) => {
                    drop(live);
                    tokio::select! {
                        _ = app.gcx.shutdown.cancelled() => return None,
                        _ = sessions.read() => {},
                    }
                    continue;
                }
            };
            if app.gcx.shutdown.is_cancelled()
                || !self.matches(&live)
                || !registered
                    .get(&live.chat_id)
                    .is_some_and(|live| Arc::ptr_eq(live, &owner))
            {
                return None;
            }
            return Some(apply(&mut live));
        }
    }

    /// Apply non-publishing cleanup to this execution's exact registered session.
    /// Cleanup may run after durable revocation, but never across an origin change.
    pub(crate) async fn with_owner_cleanup<T>(
        &self,
        app: &AppState,
        apply: impl FnOnce(&mut ChatSession) -> T,
    ) -> Option<T> {
        let owner = self.owner.upgrade()?;
        let sessions = &app.chat.sessions;
        loop {
            let mut live = owner.lock().await;
            if live.closed
                || !Arc::ptr_eq(&self.origin, &live.execution_abort)
                || !self.authority.controls_chat(&live.chat_id)
            {
                return None;
            }
            let registered = match sessions.try_read() {
                Ok(registered) => registered,
                Err(_) => {
                    drop(live);
                    let _ = sessions.read().await;
                    continue;
                }
            };
            if !registered
                .get(&live.chat_id)
                .is_some_and(|current| Arc::ptr_eq(current, &owner))
            {
                return None;
            }
            return Some(apply(&mut live));
        }
    }

    pub(super) fn matches(&self, live: &ChatSession) -> bool {
        !live.closed
            && !self.origin.load(Ordering::Acquire)
            && Arc::ptr_eq(&self.origin, &live.execution_abort)
            && self.authority.controls_chat(&live.chat_id)
    }
}
