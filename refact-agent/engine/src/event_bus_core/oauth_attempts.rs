//! Provider OAuth attempt state and its bus projection (moved from `event_bus::provider_state`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use refact_runtime_api::event_bus::{GapReason, Scope, Topic, TopicKey};
use serde::Serialize;

use super::hub::Partition;
use crate::global_context::GlobalContext;

const MAX_OAUTH_ATTEMPTS: usize = 16;
const OAUTH_ATTEMPT_TTL: std::time::Duration = std::time::Duration::from_secs(900);

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OAuthPhase {
    Pending,
    Completed,
    Failed,
    Cancelled,
    Expired,
}

#[derive(Default)]
pub(crate) struct OAuthAttempts {
    active: tokio::sync::Mutex<BTreeMap<String, OAuthAttempt>>,
    pub(crate) recent: parking_lot::Mutex<VecDeque<RecentAttempt>>,
}

pub(crate) struct RecentAttempt {
    pub(crate) id: String,
    phase: OAuthPhase,
}

impl OAuthAttempts {
    fn record(&self, id: &str, phase: OAuthPhase) {
        const MAX_RECENT: usize = 64;
        let mut recent = self.recent.lock();
        if let Some(attempt) = recent.iter_mut().find(|entry| entry.id == id) {
            attempt.phase = phase;
            return;
        }
        if recent.len() >= MAX_RECENT {
            if let Some(index) = recent
                .iter()
                .position(|entry| entry.phase != OAuthPhase::Pending)
            {
                recent.remove(index);
            }
        }
        recent.push_back(RecentAttempt {
            id: id.to_owned(),
            phase,
        });
    }
}

struct OAuthAttempt {
    id: String,
    session: String,
    phase: OAuthPhase,
    cancel: tokio_util::sync::CancellationToken,
}

#[derive(Serialize)]
struct OAuthAttemptProjection {
    phase: OAuthPhase,
}

fn publish_oauth_attempt(gcx: &GlobalContext, id: &str, phase: OAuthPhase) {
    gcx.provider_oauth_attempts.record(id, phase);
    let key = TopicKey {
        topic: Topic::ProviderOauthAttempt,
        scope: Scope::Project {
            project_id: super::project_id(gcx).to_owned(),
            chat_id: None,
            resource_id: Some(id.to_owned()),
            variant: None,
        },
    };
    if gcx
        .event_bus
        .replace(
            Partition::Project,
            key.clone(),
            &OAuthAttemptProjection {
                phase,
            },
        )
        .is_err()
    {
        gcx.event_bus
            .invalidate(Partition::Project, key, GapReason::SourceLag);
    }
}

impl OAuthAttempts {
    pub(crate) async fn start<
        T: Send + 'static,
        F: std::future::Future<Output = bool> + Send + 'static,
    >(
        &self,
        gcx: &Arc<GlobalContext>,
        provider: String,
        session: String,
        run: impl std::future::Future<Output = Result<T, OAuthPhase>> + Send + 'static,
        commit: impl FnOnce(Arc<GlobalContext>, T) -> F + Send + 'static,
    ) -> Result<String, &'static str> {
        let mut active = self.active.lock().await;
        if gcx.shutdown_flag.load(Ordering::Acquire) {
            return Err("Engine is shutting down");
        }
        if let Some(displaced) = active.remove(&provider) {
            displaced.cancel.cancel();
            if displaced.phase == OAuthPhase::Pending {
                publish_oauth_attempt(gcx, &displaced.id, OAuthPhase::Cancelled);
            }
        }
        active.retain(|_, attempt| attempt.phase == OAuthPhase::Pending);
        if active.len() >= MAX_OAUTH_ATTEMPTS {
            return Err("Too many OAuth attempts in progress");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let cancel = tokio_util::sync::CancellationToken::new();
        active.insert(
            provider.clone(),
            OAuthAttempt {
                id: id.clone(),
                session,
                phase: OAuthPhase::Pending,
                cancel: cancel.clone(),
            },
        );
        publish_oauth_attempt(gcx, &id, OAuthPhase::Pending);
        let weak = Arc::downgrade(gcx);
        let mut shutdown = gcx.event_bus.shutdown_receiver();
        let active_id = id.clone();
        gcx.event_bus.keep_producer(tokio::spawn(async move {
            if *shutdown.borrow() { return; }
            let result = tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(OAUTH_ATTEMPT_TTL, run) => result.unwrap_or(Err(OAuthPhase::Expired)),
            };
            let Some(gcx) = weak.upgrade() else { return };
            if gcx.shutdown_flag.load(Ordering::Acquire) { return; }
            let mut active = gcx.provider_oauth_attempts.active.lock().await;
            let Some(attempt) = active.get_mut(&provider).filter(|attempt| attempt.id == active_id) else { return };
            let phase = match result {
                Ok(data) => if commit(gcx.clone(), data).await { OAuthPhase::Completed } else { OAuthPhase::Failed },
                Err(phase) => phase,
            };
            attempt.phase = phase;
            publish_oauth_attempt(&gcx, &active_id, phase);
        }));
        Ok(id)
    }

    pub(crate) async fn cancel(
        &self,
        gcx: &GlobalContext,
        provider: &str,
        session: Option<&str>,
    ) -> bool {
        let mut active = self.active.lock().await;
        if !active.get(provider).is_some_and(|attempt| {
            session.is_none_or(|id| id == attempt.session || id == attempt.id)
        }) {
            return false;
        }
        let Some(attempt) = active.remove(provider) else {
            return false;
        };
        attempt.cancel.cancel();
        if attempt.phase == OAuthPhase::Pending {
            publish_oauth_attempt(gcx, &attempt.id, OAuthPhase::Cancelled);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replacing_or_canceling_an_attempt_fences_late_completion() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let commits = Arc::new(AtomicUsize::new(0));
        let (first_tx, first_rx) = oneshot::channel::<()>();
        let first_commits = commits.clone();
        let first = gcx
            .provider_oauth_attempts
            .start(
                &gcx,
                "first".into(),
                "PRIVATE_SESSION_SENTINEL".into(),
                async move { first_rx.await.map_err(|_| OAuthPhase::Failed) },
                move |_, ()| async move {
                    first_commits.fetch_add(1, Ordering::SeqCst);
                    true
                },
            )
            .await
            .unwrap();
        let (next_tx, next_rx) = oneshot::channel::<()>();
        let next_commits = commits.clone();
        let next = gcx
            .provider_oauth_attempts
            .start(
                &gcx,
                "first".into(),
                "SECOND_SESSION_SENTINEL".into(),
                async move { next_rx.await.map_err(|_| OAuthPhase::Failed) },
                move |_, ()| async move {
                    next_commits.fetch_add(1, Ordering::SeqCst);
                    true
                },
            )
            .await
            .unwrap();
        assert_ne!(first, next);
        assert!(
            !gcx.provider_oauth_attempts
                .cancel(&gcx, "first", Some("PRIVATE_SESSION_SENTINEL"))
                .await
        );
        assert!(
            gcx.provider_oauth_attempts
                .cancel(&gcx, "first", Some(&next))
                .await
        );
        let _ = first_tx.send(());
        let _ = next_tx.send(());
        tokio::task::yield_now().await;
        assert_eq!(commits.load(Ordering::SeqCst), 0);
        assert_eq!(
            serde_json::to_value(OAuthAttemptProjection {
                phase: OAuthPhase::Cancelled
            })
            .unwrap(),
            serde_json::json!({"phase":"cancelled"})
        );
    }

    #[tokio::test]
    async fn issuer_terminal_phases_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        for (name, run, expected) in [
            ("success", Ok(()), OAuthPhase::Completed),
            ("timed-out", Err(OAuthPhase::Expired), OAuthPhase::Expired),
            ("failed", Err(OAuthPhase::Failed), OAuthPhase::Failed),
        ] {
            gcx.provider_oauth_attempts
                .start(
                    &gcx,
                    name.into(),
                    "private".into(),
                    async move { run },
                    |_, ()| async { true },
                )
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    let phase = gcx
                        .provider_oauth_attempts
                        .active
                        .lock()
                        .await
                        .get(name)
                        .unwrap()
                        .phase;
                    if phase != OAuthPhase::Pending {
                        assert_eq!(phase, expected);
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
    }
}
