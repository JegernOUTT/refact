pub use refact_integrations::sessions::{IntegrationSession, get_session_hashmap_key};

use std::sync::Arc;
use tokio::sync::Mutex as AMutex;
use std::time::Duration;

use crate::global_context::GlobalContext;

const STOP_SESSION_TIMEOUT: Duration = Duration::from_secs(5);

async fn remove_expired_sessions(gcx: Arc<GlobalContext>) {
    let sessions = {
        let integration_sessions = gcx.integration_sessions.clone();
        let integration_sessions = integration_sessions.lock().await;
        integration_sessions
            .iter()
            .map(|(key, session)| (key.to_string(), session.clone()))
            .collect::<Vec<_>>()
    };

    let mut expired_entries: Vec<(String, Arc<AMutex<Box<dyn IntegrationSession>>>)> = Vec::new();
    for (key, session) in &sessions {
        let is_expired = {
            let session_locked = session.lock().await;
            session_locked.is_expired()
        };
        if is_expired {
            expired_entries.push((key.clone(), session.clone()));
        }
    }

    if !expired_entries.is_empty() {
        let integration_sessions = gcx.integration_sessions.clone();
        let mut integration_sessions = integration_sessions.lock().await;
        for (key, expired_session) in &expired_entries {
            let should_remove = integration_sessions
                .get(key)
                .map(|current| Arc::ptr_eq(current, expired_session))
                .unwrap_or(false);
            if should_remove {
                integration_sessions.remove(key);
            }
        }
    }

    let mut futures = Vec::new();
    for (_, session) in expired_entries {
        let future = {
            let mut session_locked = session.lock().await;
            session_locked.try_stop(session.clone())
        };
        let future = Box::into_pin(future);
        futures.push(future);
    }
    futures::future::join_all(futures).await;
}

pub async fn remove_expired_sessions_background_task(gcx: Arc<GlobalContext>) {
    loop {
        let shutdown_flag = gcx.shutdown_flag.clone();
        tokio::select! {
            _ = tokio::time::sleep(tokio::time::Duration::from_secs(60)) => {}
            _ = async {
                while !shutdown_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                }
            } => {
                tracing::info!("Session expiry: shutdown detected, stopping");
                return;
            }
        }
        remove_expired_sessions(gcx.clone()).await;
    }
}

async fn take_sessions(gcx: &Arc<GlobalContext>) -> Vec<Arc<AMutex<Box<dyn IntegrationSession>>>> {
    {
        let integration_sessions = gcx.integration_sessions.clone();
        let mut integration_sessions = integration_sessions.lock().await;
        let sessions = integration_sessions
            .iter()
            .map(|(_, session)| Arc::clone(session))
            .collect::<Vec<_>>();
        integration_sessions.clear();
        sessions
    }
}

pub async fn stop_sessions(gcx: Arc<GlobalContext>) {
    let sessions = match tokio::time::timeout(STOP_SESSION_TIMEOUT, take_sessions(&gcx)).await {
        Ok(sessions) => sessions,
        Err(_) => {
            tracing::warn!(
                "stop_sessions: session registry remained locked for {:?}, continuing shutdown",
                STOP_SESSION_TIMEOUT
            );
            return;
        }
    };
    let mut futures = Vec::new();
    for session in sessions {
        futures.push(tokio::time::timeout(STOP_SESSION_TIMEOUT, async move {
            let future = Box::into_pin(session.lock().await.try_stop(session.clone()));
            future.await
        }));
    }
    let results = futures::future::join_all(futures).await;
    for result in results {
        if result.is_err() {
            tracing::warn!(
                "stop_sessions: a session did not stop within {:?}, continuing shutdown",
                STOP_SESSION_TIMEOUT
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::any::Any;

    struct TestSession;

    impl IntegrationSession for TestSession {
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }

        fn is_expired(&self) -> bool {
            false
        }

        fn try_stop(
            &mut self,
            _self_arc: Arc<AMutex<Box<dyn IntegrationSession>>>,
        ) -> Box<dyn std::future::Future<Output = String> + Send> {
            Box::new(async { String::new() })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stop_sessions_deadline_includes_waiting_for_registry_lock() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let held = gcx.integration_sessions.lock().await;

        let stopping = tokio::spawn(stop_sessions(gcx.clone()));
        tokio::task::yield_now().await;
        tokio::time::advance(STOP_SESSION_TIMEOUT).await;
        tokio::task::yield_now().await;

        assert!(stopping.is_finished());
        stopping.await.unwrap();
        drop(held);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_sessions_deadline_includes_waiting_for_session_lock() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let session: Arc<AMutex<Box<dyn IntegrationSession>>> =
            Arc::new(AMutex::new(Box::new(TestSession)));
        gcx.integration_sessions
            .lock()
            .await
            .insert("held".to_string(), session.clone());
        let held = session.lock().await;

        let stopping = tokio::spawn(stop_sessions(gcx.clone()));
        tokio::task::yield_now().await;
        assert!(gcx.integration_sessions.lock().await.is_empty());
        tokio::time::advance(STOP_SESSION_TIMEOUT).await;
        tokio::task::yield_now().await;

        assert!(stopping.is_finished());
        stopping.await.unwrap();
        assert!(gcx.integration_sessions.lock().await.is_empty());
        drop(held);
    }
}
