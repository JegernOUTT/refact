use std::sync::Arc;
use std::time::Duration;

use refact_lsp::http::multiuser::RequestIdentity;
use refact_runtime_api::caller::{AccountId, AccountRole, Caller};
use refact_runtime_api::event_bus::{topic_access::AccessClass, Cursor, ErrorCode, TopicKey};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

use crate::app_state::AppState;
use crate::event_bus_core::admission::Audience;

use super::{hub, keyed};

#[cfg(test)]
tokio::task_local! {
    static AFTER_AUDIENCE_LOAD: std::cell::RefCell<Option<Box<dyn FnOnce() + Send>>>;
}

#[cfg(test)]
pub(crate) async fn after_next_audience_load<F: std::future::Future>(
    update: impl FnOnce() + Send + 'static,
    future: F,
) -> F::Output {
    AFTER_AUDIENCE_LOAD
        .scope(std::cell::RefCell::new(Some(Box::new(update))), future)
        .await
}

pub(crate) fn member(identity: &RequestIdentity) -> Option<&AccountId> {
    match &identity.caller {
        Caller::Account(account) if account.role == AccountRole::User => Some(&account.id),
        _ => None,
    }
}

pub(crate) async fn load(
    app: &AppState,
    identity: &RequestIdentity,
) -> Result<Option<Arc<Audience>>, ErrorCode> {
    let Some(account) = member(identity) else {
        return Ok(None);
    };
    let root = identity.root.as_deref().ok_or(ErrorCode::Unauthorized)?;
    let view = Audience::load(app, account, root).await?;
    #[cfg(test)]
    let _ = AFTER_AUDIENCE_LOAD.try_with(|hook| {
        if let Some(update) = hook.take() {
            update();
        }
    });
    view.check_authorization(app).await?;
    Ok(Some(Arc::new(view)))
}

pub(crate) fn permits(identity: &RequestIdentity, view: Option<&Audience>, key: &TopicKey) -> bool {
    let scoped =
        refact_lsp::event_bus::account_scoped(key.topic) && keyed::resource_id(key).is_some();
    match &identity.caller {
        Caller::Unauthenticated => false,
        Caller::Owner => !scoped,
        Caller::Account(account) if account.role == AccountRole::Admin => {
            !scoped && key.topic.access_class() != AccessClass::Host
        }
        Caller::Account(account) => {
            view.is_some_and(|view| view.account == account.id && view.allows(key))
        }
    }
}

struct Cached {
    audience: Option<Arc<Audience>>,
    expires: Instant,
}

pub(crate) struct Guard {
    app: AppState,
    identity: RequestIdentity,
    id: String,
    cache: Mutex<Cached>,
}

impl Guard {
    pub(crate) fn start(
        app: AppState,
        identity: RequestIdentity,
        id: &str,
    ) -> (Arc<Self>, AbortOnDropHandle<()>) {
        let guard = Arc::new(Self {
            app,
            identity,
            id: id.to_owned(),
            cache: Mutex::new(Cached {
                audience: None,
                expires: Instant::now(),
            }),
        });
        let monitor = guard.clone();
        let mut shutdown = guard.app.gcx.event_bus.shutdown_receiver();
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            tokio::select! {
                _ = shutdown.wait_for(|closed| *closed) => {},
                _ = monitor.watch() => {},
            }
        }));
        (guard, task)
    }

    async fn audience(&self, force: bool) -> Result<Option<Arc<Audience>>, ErrorCode> {
        if member(&self.identity).is_none() {
            return Ok(None);
        }
        let mut cache = self.cache.lock().await;
        if !force && Instant::now() < cache.expires {
            if let Some(view) = &cache.audience {
                if view.current(&self.app).await {
                    return Ok(Some(view.clone()));
                }
            }
        }
        cache.audience = load(&self.app, &self.identity).await?;
        cache.expires = Instant::now() + Duration::from_secs(15);
        Ok(cache.audience.clone())
    }

    fn close_after_refresh(&self, code: ErrorCode) {
        let hub = &self.app.gcx.event_bus;
        if code == ErrorCode::Unavailable {
            hub.restart_connection(&self.id);
        } else {
            hub.revoke_connection(&self.id);
        }
    }

    async fn watch(&self) {
        let hub = &self.app.gcx.event_bus;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if !self.identity.revalidate().await {
                hub.revoke_connection(&self.id);
                return;
            }
            if member(&self.identity).is_none() {
                continue;
            }
            let keys = hub.current_keys(&self.id);
            if keys.is_empty() {
                continue;
            }
            let view = match self.audience(false).await {
                Ok(view) => view,
                Err(ErrorCode::Unavailable) => continue,
                Err(code) => {
                    self.close_after_refresh(code);
                    return;
                }
            };
            if view
                .as_ref()
                .is_some_and(|view| !view.sources_current(&self.app))
            {
                continue;
            }
            for key in keys {
                if !permits(&self.identity, view.as_deref(), &key) {
                    hub.revoke_connection_key(&self.id, &key);
                }
            }
        }
    }

    pub(crate) async fn deliver(&self, key: &TopicKey, cursor: &Cursor) -> bool {
        let hub = &self.app.gcx.event_bus;
        let cut = if hub::scoped_list(key) {
            hub.list_audience(key, cursor)
        } else {
            None
        };
        let mut refresh = self.audience(false).await;
        if let (Ok(Some(view)), Some(cut)) = (&refresh, &cut) {
            if !view.same_access(cut) {
                refresh = self.audience(true).await;
            }
        }
        if !self.identity.revalidate().await {
            hub.revoke_connection(&self.id);
            return false;
        }
        let mut view = match refresh {
            Ok(view) => view,
            Err(code) => {
                self.close_after_refresh(code);
                return false;
            }
        };
        if view
            .as_ref()
            .is_some_and(|view| !view.sources_current(&self.app))
        {
            let refresh = self.audience(true).await;
            if !self.identity.revalidate().await {
                hub.revoke_connection(&self.id);
                return false;
            }
            view = match refresh {
                Ok(view) => view,
                Err(code) => {
                    self.close_after_refresh(code);
                    return false;
                }
            };
            if view
                .as_ref()
                .is_some_and(|view| !view.sources_current(&self.app))
            {
                // The hub already advanced; reconnect rather than losing this record.
                hub.restart_connection(&self.id);
                return false;
            }
        }
        if !permits(&self.identity, view.as_deref(), key) {
            hub.revoke_connection_key(&self.id, key);
            return false;
        }
        if hub::scoped_list(key) {
            let Some(cut) = cut else { return false };
            if hub.cursor(&hub::Partition::Project, key).as_ref() != Some(cursor)
                || !cut.sources_current(&self.app)
            {
                // An advanced source revision will produce a new, latest-only cut.
                return false;
            }
            if !view.as_ref().is_some_and(|view| view.same_access(&cut)) {
                // A grant can change back before the producer observes it, leaving this the
                // latest cursor. Do not consume it on a connection that did not deliver it.
                hub.restart_connection(&self.id);
                return false;
            }
        }
        hub.subscribed(&self.id, key)
    }
}
