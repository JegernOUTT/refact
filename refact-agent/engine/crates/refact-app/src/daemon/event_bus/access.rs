use std::collections::BTreeSet;
use std::future::{poll_fn, Future};
use std::task::Poll;
use std::time::Duration;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use refact_lsp::event_bus::account_scoped;
use refact_lsp::event_bus::hub::{Connection, Principal};
use refact_lsp::host::browser_session_cookie::{
    browser_session_from_headers, BrowserSessionCookie, BROWSER_SESSION_COOKIE,
};
use refact_lsp::http::multiuser::RequestIdentity;
use refact_runtime_api::caller::{Account, AccountRole, Caller, MultiUserMode};
use refact_runtime_api::event_bus::topic_access::AccessClass;
use refact_runtime_api::event_bus::{ControlRequest, ErrorCode, Interest, Scope, Topic, TopicKey};
use refact_runtime_api::route_access::role_policy::{
    decide_route_access, ItemDecision, PathDecision, RoleDecision, ScopeEvidence,
};
use refact_runtime_api::route_access::RouteMethod;
use tokio::sync::watch;
use tokio::time::{sleep_until, timeout, Instant};

use super::super::proxy::{check_access, check_existing_access, CheckedAccess, ProxyStreamGuard};
use super::{BusAccess, DaemonState, CONTROL_TIMEOUT};

pub(super) struct Client {
    pub route: BusAccess,
    identity: RequestIdentity,
    session: HeaderMap,
}

#[derive(Clone, Copy)]
enum WorkerCheck {
    Request,
    Monitor,
}

impl Client {
    pub(super) fn bind(
        mut route: BusAccess,
        identity: RequestIdentity,
        headers: &HeaderMap,
    ) -> Result<Self, ErrorCode> {
        let mut session = HeaderMap::new();
        if identity.mode == MultiUserMode::On {
            if matches!(identity.caller, Caller::Unauthenticated)
                || route.route_project.as_deref() != identity.project.as_ref().map(|p| p.as_str())
            {
                return Err(ErrorCode::Unauthorized);
            }
            if matches!(&identity.caller, Caller::Account(a) if a.role == AccountRole::User) {
                if route.route_project.is_none() {
                    return Err(ErrorCode::Unauthorized);
                }
                let BrowserSessionCookie::Valid(token) = browser_session_from_headers(headers)
                else {
                    return Err(ErrorCode::Unauthorized);
                };
                let mut cookie =
                    HeaderValue::from_str(&format!("{BROWSER_SESSION_COOKIE}={}", token.as_str()))
                        .map_err(|_| ErrorCode::Unauthorized)?;
                cookie.set_sensitive(true);
                session.insert(header::COOKIE, cookie);
            }
            route.principal = Principal::new(format!(
                "daemon:multiuser:{}:{}",
                identity.principal_id(),
                route.route_project.as_deref().unwrap_or("")
            ));
        }
        Ok(Self {
            route,
            identity,
            session,
        })
    }

    fn user(&self) -> Option<&Account> {
        match &self.identity.caller {
            Caller::Account(a) if a.role == AccountRole::User => Some(a),
            _ => None,
        }
    }

    pub(super) async fn valid(&self) -> bool {
        self.identity.revalidate().await
    }

    pub(super) async fn control_grants(
        &self,
        state: &DaemonState,
        request: &ControlRequest,
        subscribed: &BTreeSet<TopicKey>,
    ) -> Result<Option<CheckedAccess>, ErrorCode> {
        let keys = request
            .replace
            .iter()
            .flatten()
            .map(Interest::key)
            .chain(request.reset.iter().flatten().cloned());
        self.grants(
            state,
            keys.chain(subscribed.iter().cloned()),
            WorkerCheck::Request,
        )
        .await
    }

    async fn grants(
        &self,
        state: &DaemonState,
        keys: impl Iterator<Item = TopicKey>,
        check: WorkerCheck,
    ) -> Result<Option<CheckedAccess>, ErrorCode> {
        if self.user().is_none() {
            return Ok(None);
        }
        let project = self
            .route
            .route_project
            .as_deref()
            .ok_or(ErrorCode::Unauthorized)?;
        let (mut chats, mut tasks) = (BTreeSet::new(), BTreeSet::new());
        let mut need_project = false;
        for key in keys {
            let Scope::Project {
                project_id,
                chat_id,
                resource_id,
                ..
            } = key.scope
            else {
                continue;
            };
            if project_id != project {
                continue;
            }
            need_project = true;
            match key.topic.access_class() {
                AccessClass::Chat => chats.extend(chat_id),
                AccessClass::OwnList if key.topic == Topic::AgentsStatus => chats.extend(chat_id),
                AccessClass::Task => tasks.extend(resource_id),
                _ => {}
            }
        }
        // An idle project stream still holds a worker lease.
        if !need_project && matches!(check, WorkerCheck::Request) {
            return Ok(None);
        }
        let chats = Vec::from_iter(chats);
        let tasks = Vec::from_iter(tasks);
        let check = async {
            match check {
                WorkerCheck::Request => {
                    check_access(
                        state,
                        project,
                        &self.identity,
                        &self.session,
                        &chats,
                        &tasks,
                    )
                    .await
                }
                WorkerCheck::Monitor => {
                    check_existing_access(
                        state,
                        project,
                        &self.identity,
                        &self.session,
                        &chats,
                        &tasks,
                    )
                    .await
                }
            }
        };
        match timeout(CONTROL_TIMEOUT, check).await {
            Ok(Ok(grants)) => Ok(Some(grants)),
            Ok(Err(StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND)) => {
                Ok(None)
            }
            _ => Err(ErrorCode::Unavailable),
        }
    }

    pub(super) fn authorize(
        &self,
        key: &TopicKey,
        grants: Option<&CheckedAccess>,
    ) -> Result<(), ErrorCode> {
        let class = key.topic.access_class();
        let user = self.user();
        let mut scope = None;
        if let Scope::Project {
            project_id,
            chat_id,
            resource_id,
            ..
        } = &key.scope
        {
            if account_scoped(key.topic) && resource_id.as_deref() != user.map(|a| a.id.as_str()) {
                return Err(ErrorCode::Unauthorized);
            }
            if let Some(account) = user {
                let grants = grants
                    .filter(|g| g.project && self.route.route_project.as_ref() == Some(project_id))
                    .ok_or(ErrorCode::Unauthorized)?;
                if chat_id
                    .as_ref()
                    .is_some_and(|id| !grants.chats.contains(id))
                {
                    return Err(ErrorCode::Unauthorized);
                }
                scope = match class {
                    AccessClass::OwnList => Some(ScopeEvidence::OwnList(account.id.clone())),
                    AccessClass::Chat if chat_id.is_some() => {
                        Some(ScopeEvidence::Chat(ItemDecision::Granted))
                    }
                    AccessClass::Task
                        if resource_id
                            .as_ref()
                            .is_some_and(|id| grants.tasks.contains(id)) =>
                    {
                        Some(ScopeEvidence::Task(ItemDecision::Granted))
                    }
                    AccessClass::Workspace => {
                        Some(ScopeEvidence::Workspace(PathDecision::Validated))
                    }
                    _ => None,
                };
            }
        }
        match decide_route_access(
            self.identity.mode,
            &self.identity.caller,
            Some(RouteMethod::Get),
            Some(class),
            scope.as_ref(),
        ) {
            RoleDecision::Allow => Ok(()),
            _ => Err(ErrorCode::Unauthorized),
        }
    }

    pub(super) fn retire_denied(
        &self,
        state: &DaemonState,
        id: &str,
        keys: &BTreeSet<TopicKey>,
        grants: Option<&CheckedAccess>,
    ) {
        for key in keys {
            if self.authorize(key, grants).is_err() {
                state.event_bus.hub.revoke_connection_key(id, key);
            }
        }
    }

    async fn recheck(&self, state: &DaemonState, id: &str, revision: u64) -> Result<(), ErrorCode> {
        if !self.valid().await {
            return Err(ErrorCode::Revoked);
        }
        if self.user().is_some() {
            let hub = &state.event_bus.hub;
            let keys = hub.current_keys(id);
            let grants = self
                .grants(state, keys.iter().cloned(), WorkerCheck::Monitor)
                .await?;
            let current = state.event_bus.access.borrow();
            if *current != revision {
                return Ok(());
            }
            let grants = grants
                .filter(|grants| grants.project)
                .ok_or(ErrorCode::Revoked)?;
            self.retire_denied(state, id, &keys, Some(&grants));
        }
        Ok(())
    }
}

type Cut = Result<Option<(u64, Instant)>, ErrorCode>;

// Either the response or its independent monitor may end first. Both release the
// same guard, synchronously, including when the response was never polled.
struct StreamLease(std::sync::Arc<parking_lot::Mutex<Option<ProxyStreamGuard>>>);

impl StreamLease {
    fn release(&self) {
        drop(self.0.lock().take());
    }
}

impl Drop for StreamLease {
    fn drop(&mut self) {
        self.release();
    }
}

pub(super) struct Checks {
    checked: watch::Receiver<Cut>,
    _lease: StreamLease,
    _monitor: tokio_util::task::AbortOnDropHandle<()>,
}

impl Checks {
    pub(super) fn start(
        client: Client,
        state: std::sync::Arc<DaemonState>,
        id: &str,
        live_stream: Option<ProxyStreamGuard>,
    ) -> Self {
        let lease = StreamLease(std::sync::Arc::new(parking_lot::Mutex::new(live_stream)));
        let monitor_lease = StreamLease(lease.0.clone());
        let mut changes = state.event_bus.access.subscribe();
        let mut shutdown = state.shutdown_receiver();
        let id = id.to_owned();
        let (publish, checked) = watch::channel(Ok(None));
        // Demand must be retired even when the client is not reading its response body.
        let monitor = async move {
            let hub = &state.event_bus.hub;
            while !state.is_shutting_down() && hub.owns_connection(&client.route.principal, &id) {
                let revision = *changes.borrow_and_update();
                let result = tokio::select! {
                    biased;
                    _ = changes.changed() => continue,
                    result = client.recheck(&state, &id, revision) => result,
                };
                if let Err(code) = result {
                    monitor_lease.release();
                    hub.revoke_connection(&id);
                    let _ = publish.send_replace(Err(code));
                    return;
                }
                let deadline = Instant::now() + Duration::from_secs(1);
                let _ = publish.send_replace(Ok(Some((revision, deadline))));
                tokio::select! {
                    _ = changes.changed() => {}
                    _ = sleep_until(deadline) => {}
                }
            }
        };
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = shutdown.recv() => {}
                _ = monitor => {}
            }
        });
        Self {
            checked,
            _lease: lease,
            _monitor: tokio_util::task::AbortOnDropHandle::new(task),
        }
    }

    pub(super) async fn next(
        &mut self,
        state: &DaemonState,
        connection: &mut Connection,
    ) -> Result<Option<String>, ErrorCode> {
        loop {
            let checked = *self.checked.borrow_and_update();
            if let Some((revision, deadline)) = checked? {
                let line = connection.next_line();
                tokio::pin!(line);
                // Serialize the actual dequeue against a mutation, never holding the lock while idle.
                let next = poll_fn(|cx| {
                    let current = state.event_bus.access.borrow();
                    if *current != revision || Instant::now() >= deadline {
                        return Poll::Ready(None);
                    }
                    line.as_mut().poll(cx).map(Some)
                })
                .await;
                if let Some(record) = next {
                    return Ok(record);
                }
            }
            self.checked
                .changed()
                .await
                .map_err(|_| ErrorCode::Revoked)?;
        }
    }
}
