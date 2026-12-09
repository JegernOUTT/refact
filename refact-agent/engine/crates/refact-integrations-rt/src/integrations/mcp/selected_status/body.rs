use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::body::{Bytes, HttpBody};
use hyper::HeaderMap;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::timeout;

use super::super::session_mcp::{NativeMcpAuth, NativeMcpConnection, NativeMcpStatus};
use super::{SelectedStatusLease, StatusUnavailable};

type Pull =
    Pin<Box<dyn Future<Output = (SelectedStatusLease, Result<Bytes, StatusUnavailable>)> + Send>>;

enum BodyState {
    Ready {
        lease: SelectedStatusLease,
        initial: bool,
    },
    Pulling(Pull),
    Ended,
}

pub(super) struct SelectedStatusBody {
    state: BodyState,
    permit: Option<OwnedSemaphorePermit>,
    lock_budget: Duration,
}

impl SelectedStatusBody {
    pub(super) fn new(
        lease: SelectedStatusLease,
        permit: OwnedSemaphorePermit,
        lock_budget: Duration,
    ) -> Self {
        Self {
            state: BodyState::Ready {
                lease,
                initial: true,
            },
            permit: Some(permit),
            lock_budget,
        }
    }
}

impl HttpBody for SelectedStatusBody {
    type Data = Bytes;
    type Error = StatusUnavailable;

    fn poll_data(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Self::Data, Self::Error>>> {
        let body = self.get_mut();
        let mut pull: Pull = match std::mem::replace(&mut body.state, BodyState::Ended) {
            BodyState::Ready {
                mut lease,
                initial,
            } => {
                let lock_budget = body.lock_budget;
                Box::pin(async move {
                    if !initial {
                        lease.wait_for_change_or_close().await;
                    }
                    let result = timeout(lock_budget, lease.commit_current(encode_status))
                        .await
                        .unwrap_or(Err(StatusUnavailable::Busy));
                    (lease, result)
                })
            }
            BodyState::Pulling(pull) => pull,
            BodyState::Ended => return Poll::Ready(None),
        };

        match pull.as_mut().poll(cx) {
            Poll::Pending => {
                body.state = BodyState::Pulling(pull);
                Poll::Pending
            }
            Poll::Ready((lease, Ok(frame))) => {
                // Encoding ran under the lease fence in this very poll. Never retain a frame.
                body.state = BodyState::Ready {
                    lease,
                    initial: false,
                };
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready((lease, Err(unavailable))) => {
                drop(lease);
                drop(body.permit.take());
                Poll::Ready(Some(Err(unavailable)))
            }
        }
    }

    fn poll_trailers(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Option<HeaderMap>, Self::Error>> {
        Poll::Ready(Ok(None))
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.state, BodyState::Ended)
    }
}

fn encode_status(status: NativeMcpStatus) -> Bytes {
    let connection = match status.connection {
        NativeMcpConnection::Connected => "connected",
        NativeMcpConnection::Connecting => "connecting",
        NativeMcpConnection::Reconnecting => "reconnecting",
        NativeMcpConnection::Failed => "failed",
        NativeMcpConnection::Disconnected => "disconnected",
        NativeMcpConnection::NeedsAuth => "needs_auth",
    };
    let auth = match status.auth {
        NativeMcpAuth::NotApplicable => "not_applicable",
        NativeMcpAuth::Authenticated => "authenticated",
        NativeMcpAuth::NeedsLogin => "needs_login",
        NativeMcpAuth::NeedsReauth => "needs_reauth",
        NativeMcpAuth::Refreshing => "refreshing",
        NativeMcpAuth::Error => "error",
    };
    Bytes::from(format!(
        "event: status\ndata: {{\"connection\":\"{connection}\",\"auth\":\"{auth}\"}}\n\n"
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use futures::task::{waker, ArcWake};
    use tokio::sync::{Mutex, Semaphore};

    use super::*;
    use super::super::super::session_mcp::{MCPAuthStatus, MCPConnectionStatus, SessionMCP};
    use super::super::{SessionRegistry, SessionSlot};

    const KEY: &str = "/fixture/pin/.refact/integrations.d/mcp_http_fixture.yaml";
    const OTHER_KEY: &str = "/fixture/other/.refact/integrations.d/mcp_http_fixture.yaml";
    const BUDGET: Duration = Duration::from_millis(100);
    const INITIAL: &[u8] =
        b"event: status\ndata: {\"connection\":\"connecting\",\"auth\":\"not_applicable\"}\n\n";

    fn slot(session: SessionMCP) -> Arc<SessionSlot> {
        Arc::new(Mutex::new(Box::new(session)))
    }

    struct Fixture {
        owner: Arc<SessionSlot>,
        registry: Arc<SessionRegistry>,
    }

    impl Fixture {
        fn new() -> Self {
            let owner = slot(SessionMCP::native(KEY, serde_json::Value::Null));
            let registry = Arc::new(Mutex::new([(KEY.to_owned(), owner.clone())].into()));
            Self {
                owner,
                registry,
            }
        }

        async fn body(&self) -> SelectedStatusBody {
            let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
            let lease = SelectedStatusLease::bind(&self.registry, KEY)
                .await
                .unwrap();
            SelectedStatusBody::new(lease, permit, BUDGET)
        }

        async fn edit(&self, edit: impl FnOnce(&mut SessionMCP)) {
            let mut owner = self.owner.lock().await;
            edit(owner.as_any_mut().downcast_mut::<SessionMCP>().unwrap());
        }

        async fn publish(&self, connection: MCPConnectionStatus, auth: Option<MCPAuthStatus>) {
            self.edit(|mcp| assert!(mcp.set_status(mcp.lifecycle_epoch, Some(connection), auth)))
                .await;
        }
    }

    fn pull(body: &mut SelectedStatusBody) -> Poll<Option<Result<Bytes, StatusUnavailable>>> {
        Pin::new(body).poll_data(&mut Context::from_waker(futures::task::noop_waker_ref()))
    }

    fn assert_frame(body: &mut SelectedStatusBody, expected: &[u8]) {
        assert_eq!(
            pull(body),
            Poll::Ready(Some(Ok(Bytes::copy_from_slice(expected))))
        );
    }

    fn assert_end(body: &mut SelectedStatusBody, unavailable: StatusUnavailable) {
        assert_eq!(pull(body), Poll::Ready(Some(Err(unavailable))));
        assert!(body.is_end_stream());
        assert_eq!(pull(body), Poll::Ready(None));
    }

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl ArcWake for Wakes {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn first_poll_emits_only_compact_state_and_idle_coalesces_latest() {
        let fx = Fixture::new();
        let mut body = fx.body().await;
        assert_frame(&mut body, INITIAL);
        let wakes = Arc::new(Wakes::default());
        let waker = waker(wakes.clone());
        assert_eq!(
            Pin::new(&mut body).poll_data(&mut Context::from_waker(&waker)),
            Poll::Pending
        );
        tokio::time::advance(BUDGET * 2).await;
        // Idle does not attempt locks or start a contention timer.
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
        let registry_lock = fx.registry.lock().await;
        assert_eq!(
            Pin::new(&mut body).poll_data(&mut Context::from_waker(&waker)),
            Poll::Pending
        );
        drop(registry_lock);

        fx.publish(
            MCPConnectionStatus::NeedsAuth,
            Some(MCPAuthStatus::NeedsLogin),
        )
        .await;
        fx.publish(
            MCPConnectionStatus::Failed {
                message: "fixture diagnostic and URL".into(),
            },
            Some(MCPAuthStatus::Error("fixture credential".into())),
        )
        .await;
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert_frame(
            &mut body,
            b"event: status\ndata: {\"connection\":\"failed\",\"auth\":\"error\"}\n\n",
        );
        assert_eq!(pull(&mut body), Poll::Pending);
        fx.publish(
            MCPConnectionStatus::Failed {
                message: "different raw message".into(),
            },
            Some(MCPAuthStatus::Error("different raw auth error".into())),
        )
        .await;
        assert_eq!(pull(&mut body), Poll::Pending);
    }

    #[tokio::test]
    async fn active_pull_commits_latest_in_its_ready_poll_and_refuses_unlinked_owner() {
        let fx = Fixture::new();
        let mut body = fx.body().await;
        assert_frame(&mut body, INITIAL);
        fx.publish(MCPConnectionStatus::Connected, None).await;
        let mut owner_lock = fx.owner.lock().await;
        assert_eq!(pull(&mut body), Poll::Pending);
        let mcp = owner_lock
            .as_any_mut()
            .downcast_mut::<SessionMCP>()
            .unwrap();
        assert!(mcp.set_status(
            mcp.lifecycle_epoch,
            Some(MCPConnectionStatus::Disconnected),
            None
        ));
        drop(owner_lock);
        assert_frame(
            &mut body,
            b"event: status\ndata: {\"connection\":\"disconnected\",\"auth\":\"not_applicable\"}\n\n",
        );

        fx.publish(MCPConnectionStatus::Connected, None).await;
        let owner_lock = fx.owner.lock().await;
        assert_eq!(pull(&mut body), Poll::Pending);
        assert!(fx.registry.try_lock().unwrap().remove(KEY).is_some());
        drop(owner_lock);
        assert_end(&mut body, StatusUnavailable::Stale);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_unlink_holds_the_slot_until_the_old_publisher_retires() {
        let fx = Fixture::new();
        let slots = Arc::new(Semaphore::new(1));
        let permit = slots.clone().try_acquire_owned().unwrap();
        let lease = SelectedStatusLease::bind(&fx.registry, KEY).await.unwrap();
        let mut body = SelectedStatusBody::new(lease, permit, BUDGET);
        assert_frame(&mut body, INITIAL);

        let wakes = Arc::new(Wakes::default());
        let waker = waker(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        assert_eq!(Pin::new(&mut body).poll_data(&mut cx), Poll::Pending);
        assert!(fx.registry.lock().await.remove(KEY).is_some());
        tokio::time::advance(BUDGET * 2).await;
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
        assert_eq!(Pin::new(&mut body).poll_data(&mut cx), Poll::Pending);
        assert!(slots.try_acquire().is_err());

        fx.edit(SessionMCP::retire_native_status).await;
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert_end(&mut body, StatusUnavailable::Stale);
        assert!(slots.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn pulled_changes_never_follow_native_or_connected_detached_replacements() {
        for native in [true, false] {
            let fx = Fixture::new();
            let mut body = fx.body().await;
            assert_frame(&mut body, INITIAL);
            assert_eq!(pull(&mut body), Poll::Pending);
            fx.publish(MCPConnectionStatus::Connected, None).await;
            let replacement = if native {
                SessionMCP::native(KEY, serde_json::Value::Null)
            } else {
                let mut detached = SessionMCP::detached(KEY);
                detached.connection_status = MCPConnectionStatus::Connected;
                detached
            };
            fx.registry
                .lock()
                .await
                .insert(KEY.to_owned(), slot(replacement));
            assert_end(&mut body, StatusUnavailable::Stale);
        }
    }

    #[tokio::test]
    async fn polling_checks_epoch_channel_and_config_key_independently() {
        let fx = Fixture::new();
        let mut body = fx.body().await;
        assert_frame(&mut body, INITIAL);
        fx.publish(MCPConnectionStatus::Connected, None).await;
        fx.edit(|mcp| mcp.lifecycle_epoch = mcp.lifecycle_epoch.wrapping_add(1))
            .await;
        assert_end(&mut body, StatusUnavailable::Stale);

        let fx = Fixture::new();
        let mut body = fx.body().await;
        assert_frame(&mut body, INITIAL);
        assert_eq!(pull(&mut body), Poll::Pending);
        fx.edit(|mcp| {
            let epoch = mcp.lifecycle_epoch;
            mcp.begin_lifecycle(MCPConnectionStatus::Reconnecting {
                attempt: 5,
            });
            mcp.lifecycle_epoch = epoch;
        })
        .await;
        assert_end(&mut body, StatusUnavailable::Stale);

        let fx = Fixture::new();
        let mut body = fx.body().await;
        fx.edit(|mcp| mcp.config_path = OTHER_KEY.to_owned()).await;
        assert_end(&mut body, StatusUnavailable::Stale);
    }

    #[tokio::test(start_paused = true)]
    async fn busy_ends_active_body_without_another_change_or_late_bytes() {
        for hold_owner in [true, false] {
            let fx = Fixture::new();
            let mut body = fx.body().await;
            assert_frame(&mut body, INITIAL);
            fx.publish(MCPConnectionStatus::Connected, None).await;
            if hold_owner {
                let owner_lock = fx.owner.lock().await;
                assert_eq!(pull(&mut body), Poll::Pending);
                tokio::time::advance(BUDGET + Duration::from_millis(1)).await;
                assert_end(&mut body, StatusUnavailable::Busy);
                drop(owner_lock);
            } else {
                let registry_lock = fx.registry.lock().await;
                assert_end(&mut body, StatusUnavailable::Busy);
                drop(registry_lock);
            }
            fx.publish(MCPConnectionStatus::Disconnected, None).await;
            assert_eq!(pull(&mut body), Poll::Ready(None));
        }
    }
}
