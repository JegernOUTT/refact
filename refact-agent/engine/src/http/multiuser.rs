use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, MatchedPath, State};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_auth_core::{AccountStore, AccountSummary, AdministrationActor, ProjectId};
use refact_runtime_api::caller::{
    resolve_caller, Account, AccountId, AccountRole, Caller, CallerFacts, DaemonCredential,
    Forwarding, MultiUserMode, Origin, Peer, Server, Session,
};
use refact_runtime_api::route_access::role_policy::{decide_route_access, RoleDecision};
use refact_runtime_api::route_access::{route_access_class, RouteMethod};
use refact_runtime_api::whoami::{DisplayAccount, WhoamiError, WhoamiResponse};
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::host::auth_tokens::browser_origin::{verify_browser_same_origin, TrustedTransport};
use crate::host::auth_tokens::{origin_is_trusted_ide_webview, token_matches};
use crate::host::browser_session_cookie::{browser_session_from_headers, BrowserSessionCookie};
use crate::host::worker_forward::{worker_forward_token_from_env, WORKER_FORWARD_HEADER};
use crate::http::resource_guard;

#[cfg(test)]
mod tests;

const CALLER_HEADER: &str = "x-refact-multiuser-caller";
const WORKSPACE_CALLER_HEADER: &str = "x-refact-workspace-caller";
const DISABLE_HEADER: &str = "x-refact-multiuser-disable";
const PROJECT_HEADER: &str = "x-refact-project-id";
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const DENIED: StatusCode = StatusCode::FORBIDDEN;

#[derive(Clone)]
pub struct RequestIdentity {
    pub mode: MultiUserMode,
    pub caller: Caller,
    pub accounts: Arc<AccountStore>,
    pub project: Option<ProjectId>,
    pub root: Option<PathBuf>,
    pub mount: String,
    pub setup_allowed: bool,
    pub resume_allowed: bool,
    pub disable_allowed: bool,
    host_owner: bool,
    account: Option<AccountSummary>,
    session: Option<Arc<str>>,
    forwarded: bool,
}

tokio::task_local! {
    static CURRENT: RequestIdentity;
}

pub fn current_member() -> bool {
    CURRENT.try_with(|identity| {
        matches!(&identity.caller, Caller::Account(actor) if actor.role == AccountRole::User)
    }).unwrap_or(false)
}

pub fn current_account() -> Option<AccountSummary> {
    CURRENT
        .try_with(|identity| identity.account.clone())
        .ok()
        .flatten()
}

fn runtime_account(summary: &AccountSummary) -> Result<Account, StatusCode> {
    Ok(Account {
        id: AccountId::new(summary.id().as_str()).ok_or(UNAVAILABLE)?,
        role: match summary.role() {
            refact_auth_core::AccountRole::Admin => AccountRole::Admin,
            refact_auth_core::AccountRole::User => AccountRole::User,
        },
    })
}

impl RequestIdentity {
    pub fn is_host_owner(&self) -> bool {
        self.host_owner && self.caller == Caller::Owner
    }

    pub fn check_workspace_identity(&self) -> Result<(), StatusCode> {
        if self.caller == Caller::Unauthenticated
            || (self.mode == MultiUserMode::Off && !self.is_host_owner())
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if self.root.is_none() || self.project.is_none() {
            return Err(DENIED);
        }
        Ok(())
    }

    pub fn principal_id(&self) -> String {
        match &self.caller {
            Caller::Owner if self.mode == MultiUserMode::Off => "engine-operator".to_owned(),
            Caller::Owner => "On:owner".to_owned(),
            Caller::Unauthenticated => "on:unauthenticated".to_owned(),
            Caller::Account(account) => {
                let mut hash = Sha256::new();
                hash.update(b"refact-event-principal-v1\0");
                if let Some(token) = &self.session {
                    hash.update(token.as_bytes());
                }
                format!(
                    "on:{:?}:{}:{:x}",
                    account.role,
                    account.id.as_str(),
                    hash.finalize()
                )
            }
        }
    }

    pub fn account(&self) -> Option<&AccountSummary> {
        self.account.as_ref()
    }

    pub fn actor(&self) -> Option<AdministrationActor<'_>> {
        match &self.caller {
            Caller::Owner => Some(AdministrationActor::VerifiedHostOwner),
            Caller::Account(actor) if actor.role == AccountRole::Admin => {
                Some(AdministrationActor::VerifiedAccount(self.account()?.id()))
            }
            _ => None,
        }
    }

    pub fn whoami(&self) -> Result<WhoamiResponse, WhoamiError> {
        let display = self
            .account()
            .map(|summary| {
                let account = runtime_account(summary).map_err(|_| WhoamiError::IdMismatch)?;
                DisplayAccount::new(account.id, summary.username().as_str(), account.role)
                    .ok_or(WhoamiError::MissingAccount)
            })
            .transpose()?;
        WhoamiResponse::project(self.mode, &self.caller, display)
    }

    pub async fn revalidate(&self) -> bool {
        let store = self.accounts.clone();
        let session = self.session.clone();
        let Ok(Ok((state, summary))) =
            tokio::task::spawn_blocking(move || store.state_with_session(session.as_deref())).await
        else {
            return false;
        };
        match (self.mode, state.mode(), &self.caller) {
            (MultiUserMode::Off, refact_auth_core::MultiUserMode::Off, Caller::Owner) => true,
            (MultiUserMode::On, refact_auth_core::MultiUserMode::On, Caller::Owner) => self
                .account()
                .is_some_and(|a| Some(a.id()) == state.owner()),
            (MultiUserMode::On, refact_auth_core::MultiUserMode::On, Caller::Account(expected)) => {
                summary
                    .as_ref()
                    .is_some_and(|a| runtime_account(a).as_ref() == Ok(expected))
            }
            _ => false,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        accounts: Arc<AccountStore>,
        root: PathBuf,
        project: ProjectId,
        host_owner: bool,
        token: Option<&str>,
    ) -> Self {
        let mut identity =
            read_identity(accounts, host_owner, token.map(Arc::from)).expect("test account store");
        identity.root = Some(root);
        identity.project = Some(project);
        identity
    }
}

fn read_identity(
    accounts: Arc<AccountStore>,
    host_owner: bool,
    token: Option<Arc<str>>,
) -> Result<RequestIdentity, StatusCode> {
    let (state, session) = accounts
        .state_with_session(token.as_deref())
        .map_err(|_| UNAVAILABLE)?;
    let mode = match state.mode() {
        refact_auth_core::MultiUserMode::Off => MultiUserMode::Off,
        refact_auth_core::MultiUserMode::On => MultiUserMode::On,
    };
    let caller = match (mode, host_owner, &session) {
        (MultiUserMode::Off, _, _) | (_, true, _) => Caller::Owner,
        (_, false, Some(account)) => Caller::Account(runtime_account(account)?),
        (_, false, None) => Caller::Unauthenticated,
    };
    let account = match (mode, &caller) {
        (MultiUserMode::On, Caller::Owner) => {
            let owner = state.owner().ok_or(UNAVAILABLE)?;
            Some(
                state
                    .accounts()
                    .iter()
                    .find(|a| a.id() == owner)
                    .ok_or(UNAVAILABLE)?
                    .clone(),
            )
        }
        (MultiUserMode::On, Caller::Account(_)) => session,
        _ => None,
    };
    Ok(RequestIdentity {
        mode,
        session: matches!(caller, Caller::Account(_))
            .then_some(token)
            .flatten(),
        caller,
        account,
        accounts,
        root: None,
        project: None,
        mount: "/".into(),
        setup_allowed: mode == MultiUserMode::Off && state.owner().is_none(),
        resume_allowed: mode == MultiUserMode::Off && state.owner().is_some(),
        disable_allowed: true,
        host_owner,
        forwarded: false,
    })
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn browser_origin(headers: &HeaderMap) -> Origin {
    if !headers.contains_key(header::ORIGIN) {
        if !headers.contains_key(header::HOST) {
            return Origin::Absent;
        }
        return single(headers, "host")
            .map(|host| http_origin(&format!("http://{host}")))
            .unwrap_or(Origin::Untrusted);
    }
    let Some(value) = single(headers, "origin") else {
        return Origin::Untrusted;
    };
    if origin_is_trusted_ide_webview(value) {
        return Origin::TrustedIde;
    }
    http_origin(value)
}

fn http_origin(value: &str) -> Origin {
    let Some((scheme, host)) = value.split_once("://") else {
        return Origin::Untrusted;
    };
    if !matches!(scheme, "http" | "https")
        || host.contains(['/', '?', '#', '@', ',', '\\'])
        || host.ends_with(':')
        || host.parse::<axum::http::uri::Authority>().is_err()
    {
        return Origin::Untrusted;
    }
    match url::Url::parse(value)
        .ok()
        .and_then(|url| url.host().map(|h| h.to_owned()))
    {
        Some(url::Host::Domain(name)) if name == "localhost" => Origin::Loopback,
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => Origin::Loopback,
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => Origin::Loopback,
        _ => Origin::Untrusted,
    }
}

pub fn has_forwarding_headers(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        name.as_str().starts_with("x-forwarded")
            || matches!(
                name.as_str(),
                "forwarded"
                    | "via"
                    | "x-real-ip"
                    | "x-client-ip"
                    | "true-client-ip"
                    | "cf-connecting-ip"
                    | "fastly-client-ip"
                    | "x-cluster-client-ip"
                    | "x-original-forwarded-for"
            )
    })
}

fn direct_owner(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    verified_daemon_owner: bool,
) -> bool {
    let forwarded = has_forwarding_headers(headers);
    let facts = CallerFacts {
        server: if verified_daemon_owner {
            Server::Daemon(DaemonCredential::Verified)
        } else {
            Server::Standalone
        },
        peer: match peer {
            Some(addr) if addr.ip().to_canonical().is_loopback() => Peer::Loopback,
            Some(_) => Peer::Remote,
            None => Peer::Unknown,
        },
        origin: browser_origin(headers),
        forwarding: if forwarded {
            Forwarding::Present
        } else {
            Forwarding::Absent
        },
        session: Session::Unverified,
    };
    resolve_caller(MultiUserMode::On, facts) == Caller::Owner
}

pub async fn resolve(
    accounts: Arc<AccountStore>,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    verified_daemon_owner: bool,
) -> Result<RequestIdentity, StatusCode> {
    let owner = direct_owner(peer, headers, verified_daemon_owner);
    resolve_session(accounts, headers, owner).await
}

async fn resolve_session(
    accounts: Arc<AccountStore>,
    headers: &HeaderMap,
    host_owner: bool,
) -> Result<RequestIdentity, StatusCode> {
    let token = match browser_session_from_headers(headers) {
        BrowserSessionCookie::Valid(token) => Some(Arc::from(token.as_str())),
        _ => None,
    };
    tokio::task::spawn_blocking(move || read_identity(accounts, host_owner, token))
        .await
        .map_err(|_| UNAVAILABLE)?
}

pub(crate) fn account_store(app: &AppState) -> Result<Arc<AccountStore>, StatusCode> {
    let fixture = crate::test_mode::active();
    #[cfg(feature = "test-support")]
    let fixture = fixture || app.paths.use_config_dir_for_test_accounts;
    let path = if fixture {
        app.gcx.config_dir.join("multiuser.json")
    } else {
        crate::host::paths::multiuser_config_path().map_err(|_| UNAVAILABLE)?
    };
    AccountStore::new(path)
        .map(Arc::new)
        .map_err(|_| UNAVAILABLE)
}

pub fn forwarded_caller<'a>(
    headers: &'a HeaderMap,
    peer: Option<SocketAddr>,
    project: &str,
    expected: Option<&str>,
) -> Result<Option<&'a str>, StatusCode> {
    if !headers.contains_key(CALLER_HEADER) && !headers.contains_key(WORKER_FORWARD_HEADER) {
        return Ok(None);
    }
    if project.is_empty()
        || !peer.is_some_and(|addr| addr.ip().to_canonical().is_loopback())
        || single(headers, PROJECT_HEADER) != Some(project)
        || !single(headers, WORKER_FORWARD_HEADER)
            .zip(expected)
            .is_some_and(|(marker, expected)| {
                !expected.is_empty() && token_matches(marker, expected)
            })
    {
        return Err(DENIED);
    }
    single(headers, CALLER_HEADER).map(Some).ok_or(DENIED)
}

#[derive(Clone)]
pub struct PairedDevice(pub String);

#[derive(Clone, Copy)]
struct HttpsOwner;

fn owner_challenge() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::WWW_AUTHENTICATE, r#"Basic realm="Refact""#),
            (header::CACHE_CONTROL, "no-store"),
        ],
    )
        .into_response()
}

pub async fn standalone_https(
    State((app, password)): State<(AppState, Arc<str>)>,
    mut request: Request<Body>,
    next: Next<Body>,
) -> Response {
    use crate::host::auth_tokens::basic_auth_matches;
    if TrustedTransport::of(&request) != TrustedTransport::Https
        || !app.gcx.cmdline.daemon_endpoint.is_empty()
    {
        return refusal(DENIED);
    }
    let local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|peer| direct_owner(Some(peer.0), request.headers(), false));
    let implicit = !request.headers().contains_key(header::AUTHORIZATION)
        && (local || request.extensions().get::<PairedDevice>().is_some());
    if implicit || basic_auth_matches(request.headers(), "refact", &password) {
        request.headers_mut().remove(header::AUTHORIZATION);
        request.extensions_mut().insert(HttpsOwner);
    } else if request.headers().contains_key(header::AUTHORIZATION)
        || (request.uri().path() == "/" && request.uri().query() == Some("owner"))
    {
        return owner_challenge();
    } else if !request.uri().path().starts_with("/v1/") {
        let accounts = match account_store(&app) {
            Ok(accounts) => accounts,
            Err(status) => return refusal(status),
        };
        match resolve_session(accounts, request.headers(), false).await {
            Ok(identity) if identity.mode == MultiUserMode::On => (),
            Ok(_) => return owner_challenge(),
            Err(status) => return refusal(status),
        }
    }
    next.run(request).await
}

pub fn voice_origin_allowed<B>(request: &Request<B>) -> bool {
    owner_origin_allowed(request, true)
}

fn owner_origin_allowed<B>(request: &Request<B>, allow_remote_https: bool) -> bool {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|p| p.0);
    let headers = request.headers();
    let transport = TrustedTransport::of(request);
    if direct_owner(peer, headers, false) {
        return !headers.contains_key(header::ORIGIN)
            || browser_origin(headers) == Origin::TrustedIde
            || verify_browser_same_origin(headers, transport).is_ok();
    }
    allow_remote_https
        && peer.is_some()
        && !has_forwarding_headers(headers)
        && transport == TrustedTransport::Https
        && verify_browser_same_origin(headers, transport).is_ok()
}

async fn identify(
    app: &AppState,
    https_owner: bool,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Result<RequestIdentity, StatusCode> {
    let accounts = account_store(app)?;
    let cmd = &app.gcx.cmdline;
    let label = forwarded_caller(
        headers,
        peer,
        &cmd.project_id,
        worker_forward_token_from_env(),
    )?;
    let mut identity = if let Some(label) = label {
        let identity = resolve_session(accounts, headers, label == "owner").await?;
        let matches = match &identity.caller {
            Caller::Owner if identity.mode == MultiUserMode::Off => {
                matches!(label, "owner" | "anonymous")
            }
            Caller::Owner => label == "owner",
            Caller::Account(account) => label.strip_prefix("account:") == Some(account.id.as_str()),
            Caller::Unauthenticated => label == "anonymous",
        };
        if !matches {
            return Err(DENIED);
        }
        identity
    } else {
        resolve_session(
            accounts,
            headers,
            https_owner || direct_owner(peer, headers, false),
        )
        .await?
    };
    identity.forwarded = label.is_some();
    identity.disable_allowed =
        !identity.forwarded || single(headers, DISABLE_HEADER) == Some("allowed");
    if identity.forwarded {
        identity.mount = format!("/p/{}/", cmd.project_id);
    }
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    if let [root] = roots.as_slice() {
        let id = if cmd.project_id.is_empty() {
            hex::encode(Sha256::digest(root.to_string_lossy().as_bytes()))
        } else {
            cmd.project_id.clone()
        };
        identity.project = Some(ProjectId::parse(&id).ok_or(UNAVAILABLE)?);
        identity.root = Some(root.clone());
    }
    let can_enable = identity.project.is_some();
    identity.setup_allowed &= can_enable;
    identity.resume_allowed &= can_enable;
    Ok(identity)
}

fn method(m: &Method) -> Option<RouteMethod> {
    Some(match *m {
        Method::GET => RouteMethod::Get,
        Method::HEAD => RouteMethod::Head,
        Method::POST => RouteMethod::Post,
        Method::PATCH => RouteMethod::Patch,
        Method::PUT => RouteMethod::Put,
        Method::DELETE => RouteMethod::Delete,
        Method::OPTIONS => RouteMethod::Options,
        Method::TRACE => RouteMethod::Trace,
        _ => return None,
    })
}

fn anonymous(path: &str, method: &Method) -> bool {
    match *method {
        Method::GET | Method::HEAD => matches!(
            path,
            "/auth/whoami" | "/auth/invite/:code" | "/auth/reset/:code" | "/shared/:code"
        ),
        Method::POST => matches!(
            path,
            "/auth/login" | "/auth/logout" | "/auth/invite/:code" | "/auth/reset/:code"
        ),
        _ => false,
    }
}

fn workspace_caller_matches(identity: &RequestIdentity, headers: &HeaderMap) -> bool {
    if !headers.contains_key(WORKSPACE_CALLER_HEADER) {
        return true;
    }
    let Some(expected) = single(headers, WORKSPACE_CALLER_HEADER) else {
        return false;
    };
    match &identity.caller {
        Caller::Owner if identity.mode == MultiUserMode::Off => expected == "off:owner",
        Caller::Owner => identity.account().is_some_and(|account| {
            expected.strip_prefix("on:owner:") == Some(account.id().as_str())
        }),
        Caller::Account(account) => {
            let prefix = if account.role == AccountRole::Admin {
                "on:admin:"
            } else {
                "on:user:"
            };
            expected.strip_prefix(prefix) == Some(account.id.as_str())
        }
        Caller::Unauthenticated => false,
    }
}

async fn authorize(
    app: &AppState,
    identity: &RequestIdentity,
    path: &str,
    request: &mut Request<Body>,
) -> Result<(), StatusCode> {
    let verb = request.method();
    let auth = path.starts_with("/auth/");
    if matches!(
        path,
        "/voice/call/subscribe"
            | "/voice/call/reply"
            | "/automation/status"
            | "/chats/:chat_id/automation"
    ) {
        if !identity.is_host_owner() {
            return Err(DENIED);
        }
        if !identity.forwarded && !owner_origin_allowed(request, path.starts_with("/voice/")) {
            return Err(DENIED);
        }
    }
    if matches!(path, "/workspaces" | "/workspaces/:workspace_id") {
        identity.check_workspace_identity()?;
        let headers = request.headers();
        if !workspace_caller_matches(identity, headers) {
            return Err(DENIED);
        }
        if headers.contains_key(header::ORIGIN)
            && !(identity.is_host_owner() && browser_origin(headers) == Origin::TrustedIde)
        {
            let transport = if identity.forwarded
                && single(headers, "origin").is_some_and(|origin| origin.starts_with("https://"))
            {
                TrustedTransport::Https
            } else {
                TrustedTransport::of(request)
            };
            verify_browser_same_origin(headers, transport).map_err(|_| DENIED)?;
        }
    }
    if path == "/access/check" {
        return if *verb == Method::POST
            && identity.forwarded
            && identity.mode == MultiUserMode::On
            && identity.caller != Caller::Unauthenticated
        {
            Ok(())
        } else {
            Err(DENIED)
        };
    }
    if identity.mode == MultiUserMode::Off && !matches!(path, "/auth/whoami" | "/auth/enable") {
        return if auth
            || path.starts_with("/access/")
            || path.starts_with("/users/")
            || path == "/users"
            || path.starts_with("/shared/")
            || path == "/shares"
            || path.starts_with("/shares/")
        {
            Err(StatusCode::NOT_FOUND)
        } else {
            Ok(())
        };
    }
    let member =
        matches!(&identity.caller, Caller::Account(account) if account.role == AccountRole::User);
    let public = anonymous(path, verb);
    if !public && identity.caller == Caller::Unauthenticated {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if !identity.forwarded && (auth || matches!(identity.caller, Caller::Account(_))) {
        let mutation = !matches!(*verb, Method::GET | Method::HEAD | Method::OPTIONS);
        let ide_identity = path == "/auth/whoami"
            && matches!(*verb, Method::GET | Method::HEAD)
            && browser_origin(request.headers()) == Origin::TrustedIde
            && direct_owner(
                request
                    .extensions()
                    .get::<ConnectInfo<SocketAddr>>()
                    .map(|peer| peer.0),
                request.headers(),
                false,
            );
        if !ide_identity && (mutation || request.headers().contains_key(header::ORIGIN)) {
            verify_browser_same_origin(request.headers(), TrustedTransport::of(request))
                .map_err(|_| DENIED)?;
        }
    }
    if public {
        return Ok(());
    }
    if path == "/auth/enable" {
        return if identity.setup_allowed || identity.resume_allowed {
            Ok(())
        } else {
            Err(DENIED)
        };
    }
    if path == "/auth/disable" && !identity.disable_allowed {
        return Err(DENIED);
    }
    if identity.mode == MultiUserMode::Off {
        return Err(DENIED);
    }
    if matches!(path, "/event-bus" | "/event-bus/control" | "/event-bus/ack") {
        return Ok(());
    }
    if member
        && *verb == Method::POST
        && matches!(path, "/at-command-completion" | "/at-command-preview")
    {
        return resource_guard::authorize_request(app, identity, path, request).await;
    }
    let verb = method(verb);
    let class = verb.and_then(|verb| route_access_class(verb, path));
    match decide_route_access(identity.mode, &identity.caller, verb, class, None) {
        RoleDecision::Allow if member => {
            let root = identity.root.as_deref().ok_or(DENIED)?;
            resource_guard::member(app, &identity.caller, root).await
        }
        RoleDecision::Allow => Ok(()),
        RoleDecision::RequireScope(_) => {
            resource_guard::authorize_request(app, identity, path, request).await
        }
        RoleDecision::Deny => Err(DENIED),
    }
}

fn refusal(status: StatusCode) -> Response {
    let code = match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not_found",
        _ => "unavailable",
    };
    refusal_with_code(status, code)
}

fn refusal_with_code(status: StatusCode, code: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"code":code})),
    )
        .into_response()
}

pub async fn enforce(
    State(app): State<AppState>,
    mut request: Request<Body>,
    next: Next<Body>,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0);
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str())
        .unwrap_or_default();
    let path = path.strip_prefix("/v1").unwrap_or(path).to_owned();
    let https = TrustedTransport::of(&request) == TrustedTransport::Https;
    let https_owner = https && request.extensions().get::<HttpsOwner>().is_some();
    let mut identity = match identify(&app, https_owner, peer, request.headers()).await {
        Ok(identity) => identity,
        Err(DENIED) if path.starts_with("/browser/project/") => {
            return refusal_with_code(DENIED, "untrusted_caller");
        }
        Err(status) => return refusal(status),
    };
    if https && identity.mode == MultiUserMode::Off && !https_owner {
        return owner_challenge();
    }
    if path == "/shared/:code" && matches!(*request.method(), Method::GET | Method::HEAD) {
        identity.caller = Caller::Unauthenticated;
        identity.account = None;
        identity.session = None;
        identity.disable_allowed = false;
        request.headers_mut().remove(header::AUTHORIZATION);
        request.headers_mut().remove(header::COOKIE);
        request.headers_mut().remove(CALLER_HEADER);
        request.headers_mut().remove(WORKER_FORWARD_HEADER);
    }
    if let Err(status) = authorize(&app, &identity, &path, &mut request).await {
        return refusal(status);
    }
    request.extensions_mut().insert(identity.clone());
    CURRENT.scope(identity, next.run(request)).await
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CheckRequest {
    chat_ids: Vec<String>,
    task_ids: Vec<String>,
}

pub(crate) async fn check_access(
    State(app): State<AppState>,
    axum::Extension(identity): axum::Extension<RequestIdentity>,
    Json(query): Json<CheckRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if !identity.forwarded
        || identity.mode != MultiUserMode::On
        || identity.project.is_none()
        || query.chat_ids.len() + query.task_ids.len() > 2048
    {
        return Err(DENIED);
    }
    let root = identity.root.as_deref().ok_or(UNAVAILABLE)?;
    if query.chat_ids.is_empty() && query.task_ids.is_empty() {
        let project = match resource_guard::member(&app, &identity.caller, root).await {
            Ok(()) => true,
            Err(DENIED) => false,
            Err(status) => return Err(status),
        };
        if !identity.revalidate().await {
            return Err(DENIED);
        }
        return Ok(Json(
            serde_json::json!({"chats":[],"tasks":[],"project":project}),
        ));
    }
    let access = resource_guard::access_for(&app, &identity.caller, root).await?;
    if !identity.revalidate().await {
        return Err(DENIED);
    }
    let chats: Vec<_> = query
        .chat_ids
        .into_iter()
        .filter(|id| access.allows_chat(id))
        .collect();
    let tasks: Vec<_> = query
        .task_ids
        .into_iter()
        .filter(|id| access.allows_task(id))
        .collect();
    Ok(Json(
        serde_json::json!({"chats": chats, "tasks": tasks, "project": access.has_project_access()}),
    ))
}
