use std::collections::HashMap;
use std::sync::{Arc, Weak};
use tokio::sync::{watch, Mutex};

use crate::integrations::sessions::IntegrationSession;
use super::session_mcp::{NativeMcpStatus, SessionMCP};

mod admission;
mod body;

type SessionSlot = Mutex<Box<dyn IntegrationSession>>;
type SessionRegistry = Mutex<HashMap<String, Arc<SessionSlot>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StatusUnavailable {
    Stale,
    Busy,
}

impl std::fmt::Display for StatusUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stale => "selected MCP status is stale",
            Self::Busy => "selected MCP status is busy",
        })
    }
}

impl std::error::Error for StatusUnavailable {}

/// One selected, supervised native session lifecycle. The exact key is supplied by the caller;
/// this lease grants no access and never rebinds.
pub(super) struct SelectedStatusLease {
    registry: Weak<SessionRegistry>,
    selected_path: String,
    owner: Weak<SessionSlot>,
    epoch: u64,
    watch: watch::Receiver<NativeMcpStatus>,
}

impl SelectedStatusLease {
    pub(super) async fn bind(
        registry: &Arc<SessionRegistry>,
        selected_path: &str,
    ) -> Result<Self, StatusUnavailable> {
        let owner = registry
            .lock()
            .await
            .get(selected_path)
            .cloned()
            .ok_or(StatusUnavailable::Stale)?;
        with_current_native(registry, selected_path, &owner, |session| {
            Ok(Self {
                registry: Arc::downgrade(registry),
                selected_path: selected_path.to_owned(),
                owner: Arc::downgrade(&owner),
                epoch: session.lifecycle_epoch,
                watch: session
                    .subscribe_native_status()
                    .ok_or(StatusUnavailable::Stale)?,
            })
        })
        .await
    }

    /// Commit a snapshot (including the initial status) only while the exact entry, epoch and
    /// publisher are current. The sink must be short, synchronous and must not acquire other
    /// locks. Commit here, not after queuing the status for later emission. On `Stale`, stop;
    /// `Busy` does not consume the status and never means wait for a new watch change to retry.
    pub(super) async fn emit_current(
        &mut self,
        commit: impl FnOnce(NativeMcpStatus),
    ) -> Result<(), StatusUnavailable> {
        self.commit_current(commit).await
    }

    async fn commit_current<T>(
        &mut self,
        commit: impl FnOnce(NativeMcpStatus) -> T,
    ) -> Result<T, StatusUnavailable> {
        let (Some(registry), Some(owner)) = (self.registry.upgrade(), self.owner.upgrade()) else {
            return Err(StatusUnavailable::Stale);
        };
        let epoch = self.epoch;
        let watch = &mut self.watch;
        with_current_native(&registry, &self.selected_path, &owner, |session| {
            if session.lifecycle_epoch != epoch
                || !session
                    .subscribe_native_status()
                    .is_some_and(|current| current.same_channel(watch))
            {
                return Err(StatusUnavailable::Stale);
            }
            let status = *watch.borrow_and_update();
            Ok(commit(status))
        })
        .await
    }

    /// Wake hint only; always go through `emit_current` afterwards. Unlink-before-stop need
    /// not wake the watch immediately. Waiting (or cancelling the wait) never consumes a status.
    pub(super) async fn wait_for_change_or_close(&self) {
        let _ = self.watch.clone().changed().await;
    }
}

async fn with_current_native<T>(
    registry: &SessionRegistry,
    selected_path: &str,
    owner: &Arc<SessionSlot>,
    use_session: impl FnOnce(&SessionMCP) -> Result<T, StatusUnavailable>,
) -> Result<T, StatusUnavailable> {
    let mut locked = owner.lock().await;
    // Keep the acquired FIFO permit. Operator replacement can hold registry while awaiting
    // the entry, so never await the registry here. Both guards fence the commit: some removal
    // paths unlink before retiring a producer.
    let sessions = registry.try_lock().map_err(|_| StatusUnavailable::Busy)?;
    if !sessions
        .get(selected_path)
        .is_some_and(|current| Arc::ptr_eq(current, owner))
    {
        return Err(StatusUnavailable::Stale);
    }
    let session = locked
        .as_any_mut()
        .downcast_mut::<SessionMCP>()
        .ok_or(StatusUnavailable::Stale)?;
    if session.config_path != selected_path {
        return Err(StatusUnavailable::Stale);
    }
    use_session(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::session_mcp::{
        MCPAuthStatus, MCPConnectionStatus, NativeMcpAuth, NativeMcpConnection,
    };

    const SELECTED: &str = "/fixture/selected/.refact/integrations.d/mcp_http_shared.yaml";
    const OTHER: &str = "/fixture/other/.refact/integrations.d/mcp_http_shared.yaml";

    fn slot(session: SessionMCP) -> Arc<SessionSlot> {
        Arc::new(Mutex::new(Box::new(session)))
    }

    fn native(path: &str) -> Arc<SessionSlot> {
        slot(SessionMCP::native(path, serde_json::Value::Null))
    }

    fn registry(entries: &[(&str, &Arc<SessionSlot>)]) -> Arc<SessionRegistry> {
        Arc::new(Mutex::new(
            entries
                .iter()
                .map(|(path, session)| (path.to_string(), Arc::clone(session)))
                .collect(),
        ))
    }

    async fn edit(owner: &SessionSlot, f: impl FnOnce(&mut SessionMCP)) {
        let mut locked = owner.lock().await;
        f(locked.as_any_mut().downcast_mut::<SessionMCP>().unwrap());
    }

    async fn status(lease: &mut SelectedStatusLease) -> (NativeMcpConnection, NativeMcpAuth) {
        let mut captured = None;
        lease
            .emit_current(
                |NativeMcpStatus {
                     connection,
                     auth,
                 }| {
                    captured = Some((connection, auth));
                },
            )
            .await
            .unwrap();
        captured.unwrap()
    }

    #[tokio::test]
    async fn exact_keys_do_not_alias_same_basename_or_repair_a_mismatched_entry() {
        let selected = native(SELECTED);
        let other = native(OTHER);
        let wrong_key = "/fixture/wrong/.refact/integrations.d/mcp_http_shared.yaml";
        let registry = registry(&[(SELECTED, &selected), (OTHER, &other), (wrong_key, &other)]);
        edit(&other, |mcp| {
            assert!(mcp.set_status(
                mcp.lifecycle_epoch,
                Some(MCPConnectionStatus::Connected),
                Some(MCPAuthStatus::Authenticated),
            ));
        })
        .await;

        let mut selected = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        let mut other = SelectedStatusLease::bind(&registry, OTHER).await.unwrap();
        assert_eq!(
            status(&mut selected).await,
            (
                NativeMcpConnection::Connecting,
                NativeMcpAuth::NotApplicable
            )
        );
        assert_eq!(
            status(&mut other).await,
            (NativeMcpConnection::Connected, NativeMcpAuth::Authenticated)
        );
        for path in [
            "mcp_http_shared.yaml",
            "/fixture/selected/.refact/integrations.d/./mcp_http_shared.yaml",
            wrong_key,
        ] {
            assert!(matches!(
                SelectedStatusLease::bind(&registry, path).await,
                Err(StatusUnavailable::Stale)
            ));
        }
    }

    #[tokio::test]
    async fn connected_detached_operator_and_retired_native_never_bind() {
        let mut operator = SessionMCP::detached(SELECTED);
        operator.launched_cfg = serde_json::json!({"operator_tools": ["read"]});
        operator.connection_status = MCPConnectionStatus::Connected;
        let operator = slot(operator);
        let owner = native(OTHER);
        let registry = registry(&[(SELECTED, &operator), (OTHER, &owner)]);
        assert!(matches!(
            SelectedStatusLease::bind(&registry, SELECTED).await,
            Err(StatusUnavailable::Stale)
        ));

        let mut lease = SelectedStatusLease::bind(&registry, OTHER).await.unwrap();
        edit(&owner, SessionMCP::retire_native_status).await;
        {
            let wait = lease.wait_for_change_or_close();
            tokio::pin!(wait);
            assert!(futures::poll!(wait).is_ready());
        }
        assert!(matches!(
            SelectedStatusLease::bind(&registry, OTHER).await,
            Err(StatusUnavailable::Stale)
        ));
        // The same registry entry and epoch are still present after retirement.
        assert_eq!(
            lease
                .emit_current(|_| panic!("retired status escaped"))
                .await,
            Err(StatusUnavailable::Stale)
        );
    }

    #[tokio::test]
    async fn wake_is_only_a_hint_and_emission_reads_latest_compact_status() {
        let owner = native(SELECTED);
        let registry = registry(&[(SELECTED, &owner)]);
        let mut lease = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        assert_eq!(
            status(&mut lease).await,
            (
                NativeMcpConnection::Connecting,
                NativeMcpAuth::NotApplicable
            )
        );

        {
            let wait = lease.wait_for_change_or_close();
            tokio::pin!(wait);
            assert!(futures::poll!(wait.as_mut()).is_pending());
            edit(&owner, |mcp| {
                assert!(mcp.set_status(
                    mcp.lifecycle_epoch,
                    Some(MCPConnectionStatus::NeedsAuth),
                    Some(MCPAuthStatus::NeedsLogin),
                ));
            })
            .await;
            assert!(futures::poll!(wait).is_ready());
        }
        assert!(futures::poll!(Box::pin(lease.wait_for_change_or_close())).is_ready());
        edit(&owner, |mcp| {
            assert!(mcp.set_status(
                mcp.lifecycle_epoch,
                Some(MCPConnectionStatus::Failed {
                    message: "fixture diagnostic".into(),
                }),
                Some(MCPAuthStatus::Error("fixture auth detail".into())),
            ));
        })
        .await;
        assert_eq!(
            status(&mut lease).await,
            (NativeMcpConnection::Failed, NativeMcpAuth::Error)
        );
        let wait = lease.wait_for_change_or_close();
        tokio::pin!(wait);
        assert!(futures::poll!(wait).is_pending());
    }

    #[tokio::test]
    async fn both_epoch_and_active_watch_identity_must_match() {
        let owner = native(SELECTED);
        let registry = registry(&[(SELECTED, &owner)]);
        let mut old = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        edit(&owner, |mcp| {
            // Isolate the epoch guard with the same channel still active.
            mcp.lifecycle_epoch = old.epoch.wrapping_add(1);
        })
        .await;
        assert_eq!(
            old.emit_current(|_| panic!("wrong epoch escaped")).await,
            Err(StatusUnavailable::Stale)
        );

        edit(&owner, |mcp| {
            mcp.begin_lifecycle(MCPConnectionStatus::Reconnecting {
                attempt: 0,
            });
            // Model a reused epoch number; a new channel still cannot satisfy the old lease.
            mcp.lifecycle_epoch = old.epoch;
        })
        .await;
        assert_eq!(
            old.emit_current(|_| panic!("wrong watch escaped")).await,
            Err(StatusUnavailable::Stale)
        );
        let mut current = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        assert_eq!(
            status(&mut current).await,
            (
                NativeMcpConnection::Reconnecting,
                NativeMcpAuth::NotApplicable
            )
        );
    }

    #[tokio::test]
    async fn queued_change_cannot_escape_unlink_before_stop_or_same_key_replacement() {
        let owner = native(SELECTED);
        let registry = registry(&[(SELECTED, &owner)]);
        let mut old = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        edit(&owner, |mcp| {
            assert!(mcp.set_status(
                mcp.lifecycle_epoch,
                Some(MCPConnectionStatus::Connected),
                None
            ));
        })
        .await;
        assert!(old.watch.has_changed().unwrap());
        assert!(registry.lock().await.remove(SELECTED).is_some());
        assert!(old.watch.has_changed().unwrap()); // Still active and unseen, before try_stop.
        assert_eq!(
            old.emit_current(|_| panic!("unlinked status escaped"))
                .await,
            Err(StatusUnavailable::Stale)
        );

        registry
            .lock()
            .await
            .insert(SELECTED.to_owned(), native(SELECTED));
        assert_eq!(
            old.emit_current(|_| panic!("replacement satisfied old lease"))
                .await,
            Err(StatusUnavailable::Stale)
        );
        let mut current = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        assert_eq!(current.epoch, old.epoch);
        assert_eq!(
            status(&mut current).await,
            (
                NativeMcpConnection::Connecting,
                NativeMcpAuth::NotApplicable
            )
        );
    }

    #[tokio::test]
    async fn contended_acquisition_and_emission_do_not_pin_registry_or_rebind() {
        let owner = native(SELECTED);
        let registry = registry(&[(SELECTED, &owner)]);
        let mut old = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        let occupied = owner.lock().await;
        let bind = SelectedStatusLease::bind(&registry, SELECTED);
        let emit = old.emit_current(|_| panic!("superseded status escaped"));
        tokio::pin!(bind, emit);
        assert!(futures::poll!(bind.as_mut()).is_pending());
        assert!(futures::poll!(emit.as_mut()).is_pending());
        registry
            .try_lock()
            .expect("waiters must not hold registry")
            .insert(SELECTED.to_owned(), native(SELECTED));

        drop(occupied);
        assert!(matches!(
            futures::poll!(bind),
            std::task::Poll::Ready(Err(StatusUnavailable::Stale))
        ));
        assert_eq!(
            futures::poll!(emit),
            std::task::Poll::Ready(Err(StatusUnavailable::Stale))
        );
    }

    #[tokio::test]
    async fn queued_emissions_both_complete_for_an_unchanged_owner() {
        let owner = native(SELECTED);
        let registry = registry(&[(SELECTED, &owner)]);
        let mut first = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        let mut second = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        let mut first_status = None;
        let mut second_status = None;
        let occupied = owner.lock().await;
        {
            let first = first.emit_current(|status| first_status = Some(status));
            let second = second.emit_current(|status| second_status = Some(status));
            tokio::pin!(first, second);
            assert!(futures::poll!(first.as_mut()).is_pending());
            assert!(futures::poll!(second.as_mut()).is_pending());
            drop(occupied);

            assert!(
                futures::poll!(first).is_ready(),
                "first waiter lost its permit"
            );
            assert!(
                futures::poll!(second).is_ready(),
                "second waiter lost its permit"
            );
        }
        let expected = Some(NativeMcpStatus {
            connection: NativeMcpConnection::Connecting,
            auth: NativeMcpAuth::NotApplicable,
        });
        assert_eq!(first_status, expected);
        assert_eq!(second_status, expected);
    }

    #[tokio::test]
    async fn registry_contention_returns_busy_without_consuming_or_rebinding() {
        let owner = native(SELECTED);
        let registry = registry(&[(SELECTED, &owner)]);
        let mut lease = SelectedStatusLease::bind(&registry, SELECTED)
            .await
            .unwrap();
        edit(&owner, |mcp| {
            assert!(mcp.set_status(
                mcp.lifecycle_epoch,
                Some(MCPConnectionStatus::Connected),
                None
            ));
        })
        .await;

        let occupied = owner.lock().await;
        let bind = SelectedStatusLease::bind(&registry, SELECTED);
        tokio::pin!(bind);
        assert!(futures::poll!(bind.as_mut()).is_pending());
        let sessions = registry
            .try_lock()
            .expect("bind must wait without a registry guard");
        drop(occupied);
        assert!(matches!(
            futures::poll!(bind),
            std::task::Poll::Ready(Err(StatusUnavailable::Busy))
        ));

        {
            let emit = lease.emit_current(|_| panic!("busy emission must not commit"));
            tokio::pin!(emit);
            assert_eq!(
                futures::poll!(emit),
                std::task::Poll::Ready(Err(StatusUnavailable::Busy))
            );
        }
        assert!(lease.watch.has_changed().unwrap());
        drop(sessions);
        assert_eq!(
            status(&mut lease).await,
            (NativeMcpConnection::Connected, NativeMcpAuth::NotApplicable)
        );

        registry
            .lock()
            .await
            .insert(SELECTED.to_owned(), native(SELECTED));
        assert_eq!(
            lease
                .emit_current(|_| panic!("retry must not rebind"))
                .await,
            Err(StatusUnavailable::Stale)
        );
    }
}
