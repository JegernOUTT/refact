use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use refact_lsp::host::auth_tokens::browser_origin::TrustedTransport;
use refact_lsp::http::multiuser::{resolve, PairedDevice, RequestIdentity};
use refact_runtime_api::caller::{Caller, MultiUserMode};

use super::{multiuser, state::DaemonState};

use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_lsp::host::auth_tokens::basic_auth_matches;
use serde_json::json;

use crate::daemon::config::DaemonConfig;
pub(crate) use refact_lsp::host::auth_tokens::{
    origin_is_trusted_ide_webview, token_matches, bearer_token_from_headers,
    has_multiple_authorization_headers,
};

const BASIC_AUTH_REALM: &str = "Refact daemon";

#[derive(Clone, Default)]
pub(crate) struct DaemonAuthPolicy {
    pub token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub hook_token: Option<String>,
    pub open_hooks_allowed: bool,
}

impl DaemonAuthPolicy {
    fn basic_credentials(&self) -> Option<(&str, &str)> {
        match (self.username.as_deref(), self.password.as_deref()) {
            (Some(username), Some(password)) if !username.is_empty() && !password.is_empty() => {
                Some((username, password))
            }
            _ => None,
        }
    }

    fn requires_auth(&self) -> bool {
        self.token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
            || self.basic_credentials().is_some()
    }
}

pub(crate) fn peer_is_loopback<B>(req: &Request<B>) -> bool {
    match req.extensions().get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(addr)) => addr.ip().is_loopback(),
        None => true,
    }
}

pub(crate) fn origin_is_loopback(origin: &str) -> bool {
    let host = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin);
    let host = host.split('/').next().unwrap_or(host).trim();
    let host_no_port = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host.rsplit_once(':').map(|(left, _)| left).unwrap_or(host)
    };
    host_no_port.eq_ignore_ascii_case("localhost")
        || host_no_port
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

pub(crate) fn origin_allowed_for_loopback_or_ide(origin: &str) -> bool {
    origin_is_loopback(origin) || origin_is_trusted_ide_webview(origin)
}

pub(crate) fn protected_origin_allowed(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if origin.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    if origin_is_trusted_ide_webview(origin) {
        return true;
    }
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    if !matches!(scheme, "http" | "https")
        || authority.is_empty()
        || authority.ends_with(':')
        || authority.parse::<axum::http::uri::Authority>().is_err()
        || authority.contains(['/', '?', '#', '@', ',', '\\'])
    {
        return false;
    }
    let Ok(origin_url) = url::Url::parse(origin) else {
        return false;
    };
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(host) = hosts.next() else {
        return false;
    };
    if hosts.next().is_some() {
        return false;
    }
    let Ok(host) = host.to_str() else {
        return false;
    };
    if host.is_empty()
        || host.ends_with(':')
        || host.parse::<axum::http::uri::Authority>().is_err()
        || host.bytes().any(|b| b.is_ascii_whitespace())
        || host.contains(['/', '?', '#', '@', ',', '\\'])
    {
        return false;
    }
    let Ok(host_url) = url::Url::parse(&format!("{scheme}://{host}")) else {
        return false;
    };
    origin_url.origin() == host_url.origin()
}

fn loopback_trust_allowed<B>(req: &Request<B>) -> bool {
    if !peer_is_loopback(req) {
        return false;
    }
    match req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        None => true,
        Some(origin) if origin.eq_ignore_ascii_case("null") => false,
        Some(origin) => origin_allowed_for_loopback_or_ide(origin),
    }
}

fn paired<B>(req: &Request<B>) -> Option<&PairedDevice> {
    if TrustedTransport::of(req) == TrustedTransport::Https
        && !req.headers().contains_key(header::AUTHORIZATION)
    {
        req.extensions().get::<PairedDevice>()
    } else {
        None
    }
}

pub(crate) fn remote_authorized<B>(req: &Request<B>, policy: &DaemonAuthPolicy) -> bool {
    if paired(req).is_some() {
        return true;
    }
    if let Some((username, password)) = policy.basic_credentials() {
        if basic_auth_matches(req.headers(), username, password) {
            return true;
        }
    }
    if let Some(token) = policy
        .token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
    {
        return request_authorized(req, token);
    }
    false
}

fn unauthorized_basic() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            format!("Basic realm=\"{BASIC_AUTH_REALM}\""),
        )],
        Json(json!({"error": "Unauthorized"})),
    )
        .into_response()
}

pub(crate) const DAEMON_AUTH_COOKIE: &str = "refact_daemon_auth";
pub(crate) const DAEMON_AUTH_QUERY: &str = "daemon_token";
const PROJECT_COOKIE_PREFIX: &str = "project:";
const REDACTED_DAEMON_TOKEN: &str = "<redacted>";
const REFACT_TOKEN_HEADER: &str = "x-refact-token";

pub(crate) fn generate_token() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn resolve_token(config_token: Option<&str>) -> String {
    config_token
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(generate_token)
}

fn request_authorized<B>(req: &Request<B>, expected: &str) -> bool {
    if has_multiple_authorization_headers(req.headers()) {
        return false;
    }
    bearer_token_from_headers(req.headers())
        .map(|token| token_matches(token, expected))
        .unwrap_or(false)
        || cookie_token_matches(req, expected)
        || (query_token_allowed(req)
            && matching_daemon_query_token(req.uri().query(), expected).is_some())
}

fn hook_request_authorized<B>(req: &Request<B>, expected: &str) -> bool {
    if query_contains_daemon_token(req.uri().query()) {
        return false;
    }
    if has_multiple_authorization_headers(req.headers()) {
        return false;
    }
    bearer_token_from_headers(req.headers())
        .map(|token| token_matches(token, expected))
        .unwrap_or(false)
        || req
            .headers()
            .get(REFACT_TOKEN_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(|token| token_matches(token.trim(), expected))
            .unwrap_or(false)
}

fn cookie_token_matches<B>(req: &Request<B>, expected: &str) -> bool {
    req.headers().get_all(header::COOKIE).iter().any(|value| {
        value
            .to_str()
            .map(|value| daemon_cookie_token_matches(value, expected, req.uri().path()))
            .unwrap_or(false)
    })
}

fn daemon_cookie_token_matches(value: &str, expected: &str, path: &str) -> bool {
    value.split(';').any(|cookie| {
        let Some((name, token)) = cookie.trim().split_once('=') else {
            return false;
        };
        name.trim() == DAEMON_AUTH_COOKIE && cookie_value_authorizes(token.trim(), expected, path)
    })
}

fn cookie_value_authorizes(value: &str, expected: &str, path: &str) -> bool {
    if token_matches(value, expected) {
        return !is_project_api_path(path);
    }
    let Some((project_id, token)) = project_cookie_parts(value) else {
        return false;
    };
    project_cookie_signature_matches(project_id, token, expected)
        && project_cookie_authorizes_path(project_id, path)
}

fn project_cookie_parts(value: &str) -> Option<(&str, &str)> {
    value
        .strip_prefix(PROJECT_COOKIE_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .filter(|(project_id, token)| !project_id.is_empty() && !token.is_empty())
}

fn project_cookie_authorizes_path(project_id: &str, path: &str) -> bool {
    requested_project_id(path)
        .map(|requested| requested == project_id)
        .unwrap_or_else(|| is_static_asset_path(path))
}

fn query_token_allowed<B>(req: &Request<B>) -> bool {
    req.method() == Method::GET
        && (req.uri().path() == "/" || is_project_index_path(req.uri().path()))
}

fn is_public_request<B>(req: &Request<B>) -> bool {
    (req.method() == Method::GET && req.uri().path() == "/daemon/v1/status")
        || (req.method() == Method::GET && is_static_asset_path(req.uri().path()))
}

fn is_hook_request<B>(req: &Request<B>) -> bool {
    let path = req.uri().path();
    path == "/hooks" || path == "/hooks/" || path.starts_with("/hooks/")
}

fn is_static_asset_path(path: &str) -> bool {
    path.starts_with("/dist/chat/")
}

pub(super) fn is_project_index_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/p/") else {
        return false;
    };
    let rest = rest.trim_end_matches('/');
    !rest.is_empty() && !rest.contains('/')
}

fn is_project_api_path(path: &str) -> bool {
    requested_project_id(path)
        .map(|project_id| {
            let prefix = format!("/p/{project_id}/v1");
            path == prefix || path.starts_with(&format!("{prefix}/"))
        })
        .unwrap_or(false)
}

pub(crate) fn project_cookie_value(project_id: &str, token: &str) -> String {
    format!(
        "{PROJECT_COOKIE_PREFIX}{project_id}:{}",
        project_cookie_signature(project_id, token)
    )
}

fn project_cookie_signature(project_id: &str, token: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2_observation::Sha256>::new_from_slice(token.as_bytes())
        .expect("HMAC accepts arbitrary key lengths");
    mac.update(b"refact.daemon.project-cookie.v1\0");
    mac.update(project_id.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn project_cookie_signature_matches(project_id: &str, signature: &str, expected: &str) -> bool {
    token_matches(signature, &project_cookie_signature(project_id, expected))
}

pub(crate) fn project_cookie_from_headers(
    headers: &HeaderMap,
    project_id: &str,
    expected: &str,
) -> Option<String> {
    if has_multiple_authorization_headers(headers) {
        return None;
    }
    if let Some(token) =
        bearer_token_from_headers(headers).filter(|token| token_matches(token, expected))
    {
        return Some(project_cookie_value(project_id, token));
    }
    headers.get_all(header::COOKIE).iter().find_map(|value| {
        value.to_str().ok().and_then(|value| {
            value.split(';').find_map(|cookie| {
                let (name, token) = cookie.trim().split_once('=')?;
                if name.trim() != DAEMON_AUTH_COOKIE {
                    return None;
                }
                let token = token.trim();
                if token_matches(token, expected) {
                    return Some(project_cookie_value(project_id, token));
                }
                let (cookie_project_id, project_token) = project_cookie_parts(token)?;
                (cookie_project_id == project_id
                    && project_cookie_signature_matches(project_id, project_token, expected))
                .then(|| project_cookie_value(project_id, expected))
            })
        })
    })
}

pub(crate) fn requested_project_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/p/")?;
    let project_id = rest.split('/').next().unwrap_or_default();
    (!project_id.is_empty()).then_some(project_id)
}

pub(crate) fn matching_daemon_query_token(query: Option<&str>, expected: &str) -> Option<String> {
    query.and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, token)| name == DAEMON_AUTH_QUERY && token_matches(token, expected))
            .map(|(_, token)| token.into_owned())
    })
}

fn query_contains_daemon_token(query: Option<&str>) -> bool {
    query
        .map(|query| {
            url::form_urlencoded::parse(query.as_bytes()).any(|(name, _)| name == DAEMON_AUTH_QUERY)
        })
        .unwrap_or(false)
}

pub(crate) fn query_without_daemon_token(query: Option<&str>) -> Option<String> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    let mut kept = false;
    for (name, value) in url::form_urlencoded::parse(query?.as_bytes()) {
        if name == DAEMON_AUTH_QUERY {
            continue;
        }
        kept = true;
        serializer.append_pair(&name, &value);
    }
    kept.then(|| serializer.finish())
}

pub(crate) fn redact_daemon_query_token(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut cursor = 0;
    while let Some((value_start, value_end)) = next_daemon_token_value(value, cursor) {
        out.push_str(&value[cursor..value_start]);
        out.push_str(REDACTED_DAEMON_TOKEN);
        cursor = value_end;
    }
    if cursor == 0 {
        return value.to_string();
    }
    out.push_str(&value[cursor..]);
    out
}

pub(crate) fn daemon_lan_auth_ok(config: &DaemonConfig) -> bool {
    if !config.auth.enabled {
        return false;
    }
    let has_token = config
        .auth
        .token
        .as_deref()
        .map(|token| !token.trim().is_empty())
        .unwrap_or(false);
    let has_basic = config
        .auth
        .username
        .as_deref()
        .map(|value| !value.is_empty())
        .unwrap_or(false)
        && config
            .auth
            .password
            .as_deref()
            .map(|value| !value.is_empty())
            .unwrap_or(false);
    has_token || has_basic
}

pub(crate) fn hooks_unauthenticated_allowed_for_bind(bind: &str) -> bool {
    bind.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

pub(crate) fn validate_hooks_auth_policy(
    config: &DaemonConfig,
    bind_ip: IpAddr,
) -> Result<(), String> {
    if !config.hooks.enabled || config.auth.enabled || bind_ip.is_loopback() {
        return Ok(());
    }
    if config
        .hooks
        .token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty())
    {
        return Ok(());
    }
    Err("daemon hooks without hooks.token or daemon auth are only allowed on loopback binds; set hooks.token, enable auth, or bind to 127.0.0.1/::1".to_string())
}

fn next_daemon_token_value(value: &str, from: usize) -> Option<(usize, usize)> {
    for (offset, ch) in value[from..].char_indices() {
        if ch != '=' {
            continue;
        }
        let eq = from + offset;
        let name_start = param_name_start(value, eq);
        let name = &value[name_start..eq];
        if decoded_param_name_matches(name) {
            let value_start = eq + ch.len_utf8();
            let value_end = value[value_start..]
                .find(is_token_delimiter)
                .map(|end| value_start + end)
                .unwrap_or(value.len());
            return Some((value_start, value_end));
        }
    }
    None
}

fn param_name_start(value: &str, eq: usize) -> usize {
    value[..eq]
        .char_indices()
        .rev()
        .find(|(_, ch)| is_param_start_delimiter(*ch))
        .map(|(index, ch)| index + ch.len_utf8())
        .unwrap_or(0)
}

fn decoded_param_name_matches(name: &str) -> bool {
    if name == DAEMON_AUTH_QUERY {
        return true;
    }
    let pair = format!("{name}=x");
    url::form_urlencoded::parse(pair.as_bytes())
        .next()
        .map(|(name, _)| name == DAEMON_AUTH_QUERY)
        .unwrap_or(false)
}

fn is_param_start_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '?' | '&' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | '<' | '>' | '(' | '{' | '['
    )
}

fn is_token_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '&' | '#' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | '<' | '>' | ')' | '}' | ']'
    )
}

#[derive(Clone)]
pub(super) struct BusAccess {
    pub route_project: Option<String>,
    pub principal: refact_lsp::event_bus::hub::Principal,
}

fn bus_project(path: &str) -> Option<Option<&str>> {
    match path {
        "/daemon/v1/event-bus" | "/daemon/v1/event-bus/control" | "/daemon/v1/event-bus/ack" => {
            Some(None)
        }
        _ => {
            let (id, tail) = path.strip_prefix("/p/")?.split_once('/')?;
            (!id.is_empty()
                && matches!(
                    tail,
                    "v1/event-bus" | "v1/event-bus/control" | "v1/event-bus/ack"
                ))
            .then_some(Some(id))
        }
    }
}

fn bus_authorize<B>(
    policy: &DaemonAuthPolicy,
    request: &Request<B>,
    route_project: Option<&str>,
) -> Result<BusAccess, StatusCode> {
    let headers = request.headers();
    if request.uri().query().is_some() || has_multiple_authorization_headers(headers) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let origin = headers.get(header::ORIGIN);
    let same_origin = origin
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let Ok(origin) = value.parse::<axum::http::Uri>() else {
                return false;
            };
            matches!(origin.scheme_str(), Some("http" | "https"))
                && origin.path() == "/"
                && origin.query().is_none()
                && origin
                    .authority()
                    .zip(
                        headers
                            .get(header::HOST)
                            .and_then(|host| host.to_str().ok()),
                    )
                    .is_some_and(|(authority, host)| authority.as_str().eq_ignore_ascii_case(host))
        });
    let identity = request
        .extensions()
        .get::<RequestIdentity>()
        .filter(|i| i.mode == MultiUserMode::On);
    let ide = identity.is_some_and(|i| i.caller == Caller::Owner)
        && peer_is_loopback(request)
        && origin
            .and_then(|v| v.to_str().ok())
            .is_some_and(origin_is_trusted_ide_webview);
    if headers.get_all(header::ORIGIN).iter().count() > 1
        || (origin.is_some() && !same_origin && !ide)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(identity) = identity {
        if matches!(identity.caller, Caller::Account(_)) || ide {
            if !ide
                && (headers
                    .get_all("sec-fetch-site")
                    .iter()
                    .any(|site| site != "same-origin" && site != "none")
                    || (request.method() == Method::POST && !same_origin))
            {
                return Err(StatusCode::FORBIDDEN);
            }
            return Ok(BusAccess {
                route_project: route_project.map(str::to_owned),
                principal: refact_lsp::event_bus::hub::Principal::new(identity.principal_id()),
            });
        }
    }
    let token = policy.token.as_deref().filter(|token| !token.is_empty());
    let has_daemon_cookie = headers.get_all(header::COOKIE).iter().any(|header| {
        header.to_str().is_ok_and(|value| {
            value.split(';').any(|cookie| {
                cookie
                    .split_once('=')
                    .is_some_and(|(name, _)| name.trim() == DAEMON_AUTH_COOKIE)
            })
        })
    });
    let local_bus_host = headers.get(header::HOST).is_none_or(|value| {
        value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<axum::http::uri::Authority>().ok())
            .is_some_and(|authority| origin_is_loopback(authority.host()))
    });
    if let Some(device) = paired(request) {
        return Ok(BusAccess {
            route_project: route_project.map(str::to_owned),
            principal: refact_lsp::event_bus::hub::Principal::new(format!(
                "daemon:device:{}:{}",
                device.0,
                route_project.unwrap_or("")
            )),
        });
    }
    let authority = if let Some(value) = bearer_token_from_headers(headers) {
        if !token.is_some_and(|token| token_matches(value, token)) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        "bearer"
    } else if policy
        .basic_credentials()
        .is_some_and(|(username, password)| basic_auth_matches(headers, username, password))
    {
        if request.method() == Method::POST
            && origin.is_none()
            && headers.contains_key("sec-fetch-site")
        {
            return Err(StatusCode::FORBIDDEN);
        }
        "basic"
    } else if headers.contains_key(header::AUTHORIZATION) {
        return Err(StatusCode::UNAUTHORIZED);
    } else if has_daemon_cookie {
        if headers
            .get("sec-fetch-site")
            .is_some_and(|site| site != "same-origin" && site != "none")
            || (request.method() == Method::POST && !same_origin)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        if !token.is_some_and(|token| cookie_token_matches(request, token)) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        "cookie"
    } else if peer_is_loopback(request) && local_bus_host {
        if headers
            .get("sec-fetch-site")
            .is_some_and(|site| site != "same-origin" && site != "none")
        {
            return Err(StatusCode::FORBIDDEN);
        }
        "loopback"
    } else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    Ok(BusAccess {
        route_project: route_project.map(str::to_owned),
        principal: refact_lsp::event_bus::hub::Principal::new(format!(
            "daemon:{authority}:{}",
            route_project.unwrap_or("")
        )),
    })
}

pub(crate) async fn enforce<B>(
    state: Arc<DaemonState>,
    mut req: Request<B>,
    next: Next<B>,
) -> Response
where
    B: Send + 'static,
{
    let mut policy = super::server::auth_policy(&state);
    if is_hook_request(&req) {
        if query_contains_daemon_token(req.uri().query()) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "Unauthorized"})),
            )
                .into_response();
        }
        let expected = policy
            .hook_token
            .as_deref()
            .filter(|token| !token.trim().is_empty())
            .or_else(|| {
                policy
                    .token
                    .as_deref()
                    .filter(|token| !token.trim().is_empty())
            });
        match expected {
            Some(expected) => {
                if !hook_request_authorized(&req, expected) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "Unauthorized"})),
                    )
                        .into_response();
                }
            }
            None if policy.open_hooks_allowed => {}
            None => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"error": "hooks require hooks.token or daemon auth on non-loopback binds"})),
                )
                    .into_response();
            }
        }
        return next.run(req).await;
    }
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let legacy =
        paired(&req).is_some() || (policy.requires_auth() && remote_authorized(&req, &policy));
    let transport = state
        .auth_token
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty() && request_authorized(&req, token));
    let mut identity = match resolve(
        state.accounts.clone(),
        peer,
        req.headers(),
        legacy || transport,
    )
    .await
    {
        Ok(identity) => identity,
        Err(status) => return multiuser::refusal(status),
    };
    let enabled = identity.mode == MultiUserMode::On;
    let bus = bus_project(req.uri().path());
    let scheme = TrustedTransport::of(&req);
    if !enabled {
        let local = loopback_trust_allowed(&req)
            && (scheme == TrustedTransport::Http || identity.is_host_owner());
        // A running network listener can outlive the account file or a CLI mode change.
        if !state.public_ip().is_loopback()
            && !daemon_lan_auth_ok(&state.config)
            && paired(&req).is_none()
            && peer.is_some()
            && !(local && identity.is_host_owner())
            && !is_public_request(&req)
        {
            return unauthorized_basic();
        }
        let project_setup = req.method() == Method::POST
            && multiuser::api_path(req.uri().path()) == Some("auth/enable")
            && requested_project_id(req.uri().path()).is_some()
            && state.public_ip().is_loopback()
            && peer.is_some_and(|addr| addr.ip().is_loopback())
            && !policy.requires_auth();
        if bus.is_none() && !local && !is_public_request(&req) && !legacy && !project_setup {
            return unauthorized_basic();
        }
    }
    if enabled || (bus.is_some() && peer_is_loopback(&req)) {
        policy.token = state.auth_token.clone();
    }
    let path = req.uri().path();
    if scheme == TrustedTransport::Https
        && req.method() == Method::GET
        && path == "/"
        && req.uri().query() == Some("owner")
        && !legacy
        && policy.basic_credentials().is_some()
    {
        return unauthorized_basic();
    }
    if matches!(
        multiuser::api_path(path),
        Some("voice/call/subscribe" | "voice/call/reply")
    ) && !identity.is_host_owner()
    {
        return multiuser::refusal(StatusCode::FORBIDDEN);
    }
    let changed = multiuser::access_mutation(path, req.method());
    let private = enabled && !is_static_asset_path(path) && bus.is_none();
    let form_page = matches!(path, "/" | "/picker") || is_project_index_path(path);
    if let Err(status) = multiuser::authorize(
        &state,
        &mut identity,
        path,
        req.method(),
        req.headers(),
        scheme,
    )
    .await
    {
        return multiuser::refusal(status);
    }
    let bus = bus.map(|project| project.map(str::to_owned));
    req.extensions_mut().insert(identity);
    if let Some(project) = bus {
        match bus_authorize(&policy, &req, project.as_deref()) {
            Ok(access) => {
                req.extensions_mut().insert(access);
            }
            Err(status) => return multiuser::refusal(status),
        }
    }
    let mut response = next.run(req).await;
    if enabled {
        response.headers_mut().remove(header::WWW_AUTHENTICATE);
    }
    if private {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("private, no-store"),
        );
        response.headers_mut().insert(
            "referrer-policy",
            // A no-referrer document posts native forms with Origin: null.
            axum::http::HeaderValue::from_static(if form_page {
                "same-origin"
            } else {
                "no-referrer"
            }),
        );
    }
    if changed && (response.status().is_success() || response.status() == StatusCode::SEE_OTHER) {
        state.event_bus.access_changed();
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::routing::get;
    use axum::Router;
    use std::net::SocketAddr;

    fn request(uri: &str) -> Request<Body> {
        Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    fn request_from(peer: SocketAddr, origin: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder().uri("/p/project/v1/ping");
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        let mut req = builder.body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        req
    }

    async fn router_response(peer: SocketAddr, origin: Option<&str>) -> StatusCode {
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let mut config = DaemonConfig::default();
        config.auth.enabled = true;
        let state = DaemonState::new_with_daemon_dir(
            config,
            crate::daemon::events::EventBus::new(dir.path().join("events.jsonl")),
            Some("secret".into()),
            dir.path().to_owned(),
            0,
        );
        let app = Router::new()
            .route("/p/project/v1/ping", get(|| async { StatusCode::OK }))
            .layer(axum::middleware::from_fn(move |req, next| {
                enforce(state.clone(), req, next)
            }));
        app.oneshot(request_from(peer, origin))
            .await
            .unwrap()
            .status()
    }

    #[test]
    fn resolve_token_uses_config_when_set() {
        assert_eq!(resolve_token(Some("my-token")), "my-token");
    }

    #[tokio::test]
    async fn project_setup_at_a_custom_hostname_keeps_daemon_admission_scoped() {
        use axum::routing::post;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let router = |auth: bool| {
            let mut config = DaemonConfig::default();
            config.auth.enabled = auth;
            let state = DaemonState::new_with_daemon_dir(
                config,
                crate::daemon::events::EventBus::new(dir.path().join("events.jsonl")),
                Some("fixture-transport".into()),
                dir.path().to_owned(),
                0,
            );
            let endpoint = |axum::Extension(identity): axum::Extension<RequestIdentity>| async move {
                assert!(identity.setup_allowed);
                assert!(!identity.is_host_owner());
                StatusCode::NO_CONTENT
            };
            Router::new()
                .route("/p/demo/v1/auth/whoami", get(endpoint))
                .route("/p/demo/v1/auth/enable", post(endpoint))
                .route("/p/demo/v1/chats", post(endpoint))
                .layer(axum::middleware::from_fn(move |req, next| {
                    enforce(state.clone(), req, next)
                }))
        };
        let local = "127.0.0.1:4012";
        let origin = "http://workspace.test:8488";
        let send = |auth, peer: &str, api, site: Option<&str>| {
            let mut request = Request::builder()
                .method(if api == "auth/whoami" { "GET" } else { "POST" })
                .uri(format!("/p/demo/v1/{api}"))
                .header(header::HOST, "workspace.test:8488")
                .header("x-forwarded-for", "192.0.2.10")
                .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            if let Some(site) = site {
                request = request.header(header::ORIGIN, site);
            }
            router(auth).oneshot(request.body(Body::empty()).unwrap())
        };
        let who = send(false, local, "auth/whoami", None).await.unwrap();
        assert_eq!(who.status(), StatusCode::NO_CONTENT);
        let enable = send(false, local, "auth/enable", Some(origin))
            .await
            .unwrap();
        assert_eq!(enable.status(), StatusCode::NO_CONTENT);
        let denied = StatusCode::FORBIDDEN;
        let challenge = StatusCode::UNAUTHORIZED;
        let remote = "192.0.2.10:4012";
        let other = "http://other.test";
        for (auth, peer, api, site, expected) in [
            (false, local, "auth/enable", None, denied),
            (false, local, "auth/enable", Some(other), denied),
            (true, local, "auth/enable", Some(origin), challenge),
            (false, remote, "auth/enable", Some(origin), challenge),
            (false, local, "chats", Some(origin), challenge),
        ] {
            let response = send(auth, peer, api, site).await.unwrap();
            assert_eq!(response.status(), expected, "{peer} {api} {site:?}");
        }
    }

    #[test]
    fn resolve_token_generates_uuid_when_none() {
        let t = resolve_token(None);
        assert_eq!(t.len(), 36);
    }

    #[test]
    fn resolve_token_generates_when_blank() {
        let t = resolve_token(Some(""));
        assert!(!t.is_empty());
        assert_ne!(t, "");
    }

    #[test]
    fn token_matches_rejects_unequal_tokens() {
        assert!(!token_matches("secret-token", "secret-taken"));
    }

    #[test]
    fn token_matches_rejects_length_mismatch() {
        assert!(!token_matches("secret-token", "secret-token-extra"));
        assert!(!token_matches("secret-token-extra", "secret-token"));
    }

    #[test]
    fn auth_middleware_accepts_bearer_token() {
        let request = Request::builder()
            .uri("/daemon/v1/projects")
            .header(header::AUTHORIZATION, "Bearer secret-token")
            .body(Body::empty())
            .unwrap();

        assert!(request_authorized(&request, "secret-token"));
    }

    #[test]
    fn auth_middleware_accepts_ows_and_case_insensitive_bearer_scheme() {
        let request = Request::builder()
            .uri("/daemon/v1/projects")
            .header(header::AUTHORIZATION, "  bEaReR \t secret-token  ")
            .body(Body::empty())
            .unwrap();

        assert!(request_authorized(&request, "secret-token"));
    }

    #[test]
    fn auth_middleware_rejects_multiple_authorization_headers() {
        let mut request = Request::builder()
            .uri("/daemon/v1/projects")
            .header(header::AUTHORIZATION, "Bearer secret-token")
            .header(header::COOKIE, "refact_daemon_auth=secret-token")
            .body(Body::empty())
            .unwrap();
        request.headers_mut().append(
            header::AUTHORIZATION,
            "Bearer secret-token".parse().unwrap(),
        );

        assert!(!request_authorized(&request, "secret-token"));
    }

    #[test]
    fn auth_middleware_accepts_global_cookie_for_picker_and_control_plane() {
        let request = Request::builder()
            .uri("/")
            .header(
                header::COOKIE,
                "theme=dark; refact_daemon_auth=secret-token",
            )
            .body(Body::empty())
            .unwrap();

        assert!(request_authorized(&request, "secret-token"));

        let control = Request::builder()
            .uri("/daemon/v1/projects")
            .header(header::COOKIE, "refact_daemon_auth=secret-token")
            .body(Body::empty())
            .unwrap();
        let project_api = Request::builder()
            .uri("/p/project/v1/chats")
            .header(header::COOKIE, "refact_daemon_auth=secret-token")
            .body(Body::empty())
            .unwrap();

        assert!(request_authorized(&control, "secret-token"));
        assert!(!request_authorized(&project_api, "secret-token"));
    }

    #[test]
    fn auth_middleware_accepts_query_token_for_bootstrap_only() {
        assert!(request_authorized(
            &request("/?daemon_token=secret-token"),
            "secret-token"
        ));
        assert!(request_authorized(
            &request("/p/project/?daemon_token=secret-token"),
            "secret-token"
        ));
        assert!(!request_authorized(
            &request("/daemon/v1/projects?daemon_token=secret-token"),
            "secret-token"
        ));
        assert!(!request_authorized(
            &request("/p/project/v1/chats?daemon_token=secret-token"),
            "secret-token"
        ));
    }

    #[test]
    fn auth_middleware_rejects_wrong_token_from_all_sources() {
        let request = Request::builder()
            .uri("/daemon/v1/projects?daemon_token=wrong-query")
            .header(header::AUTHORIZATION, "Bearer wrong-bearer")
            .header(header::COOKIE, "refact_daemon_auth=wrong-cookie")
            .body(Body::empty())
            .unwrap();

        assert!(!request_authorized(&request, "secret-token"));
    }

    #[test]
    fn project_cookie_authorizes_only_matching_project_and_static_assets() {
        let cookie = format!(
            "refact_daemon_auth={}",
            project_cookie_value("project-a", "secret-token")
        );
        let same_project = Request::builder()
            .uri("/p/project-a/v1/chats")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let other_project = Request::builder()
            .uri("/p/project-b/v1/chats")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let control_plane = Request::builder()
            .uri("/daemon/v1/projects")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let asset = Request::builder()
            .uri("/dist/chat/style.css")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap();

        assert!(request_authorized(&same_project, "secret-token"));
        assert!(!request_authorized(&other_project, "secret-token"));
        assert!(!request_authorized(&control_plane, "secret-token"));
        assert!(request_authorized(&asset, "secret-token"));
    }

    #[test]
    fn bus_auth_covers_the_frame_ack_path_and_refuses_rebinding_and_cross_site_callers() {
        assert_eq!(bus_project("/daemon/v1/event-bus/ack"), Some(None));
        assert_eq!(bus_project("/p/a/v1/event-bus/ack"), Some(Some("a")));
        assert_eq!(bus_project("/p/a/v1/event-bus/ack/x"), None);
        let policy = DaemonAuthPolicy::default();
        let bus =
            |method: Method, path: &str, host: &str, origin: Option<&str>, site: Option<&str>| {
                let mut builder = Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::HOST, host);
                if let Some(origin) = origin {
                    builder = builder.header(header::ORIGIN, origin);
                }
                if let Some(site) = site {
                    builder = builder.header("sec-fetch-site", site);
                }
                let mut request = builder.body(Body::empty()).unwrap();
                request.extensions_mut().insert(ConnectInfo(
                    "127.0.0.1:41000".parse::<SocketAddr>().unwrap(),
                ));
                bus_authorize(&policy, &request, bus_project(path).unwrap()).map(|_| ())
            };
        for path in [
            "/p/a/v1/event-bus",
            "/p/a/v1/event-bus/control",
            "/p/a/v1/event-bus/ack",
        ] {
            let post = if path.ends_with("event-bus") {
                Method::GET
            } else {
                Method::POST
            };
            assert!(bus(
                post.clone(),
                path,
                "127.0.0.1:8488",
                Some("http://127.0.0.1:8488"),
                Some("same-origin")
            )
            .is_ok());
            assert!(
                bus(post.clone(), path, "evil.example:8488", None, None).is_err(),
                "{path}"
            );
            assert!(
                bus(
                    post.clone(),
                    path,
                    "evil.example:8488",
                    Some("http://evil.example:8488"),
                    None
                )
                .is_err(),
                "{path}"
            );
            assert_eq!(
                bus(
                    post,
                    path,
                    "127.0.0.1:8488",
                    Some("https://evil.example"),
                    Some("cross-site")
                ),
                Err(StatusCode::FORBIDDEN),
                "{path}"
            );
        }
    }

    #[test]
    fn loopback_bus_trust_refuses_a_cross_site_fetch_without_an_origin() {
        let policy = DaemonAuthPolicy::default();
        let bus = |method: Method, path: &str, site: Option<&str>| {
            let mut builder = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "127.0.0.1:8488");
            if let Some(site) = site {
                builder = builder.header("sec-fetch-site", site);
            }
            let mut request = builder.body(Body::empty()).unwrap();
            request.extensions_mut().insert(ConnectInfo(
                "127.0.0.1:41000".parse::<SocketAddr>().unwrap(),
            ));
            bus_authorize(&policy, &request, bus_project(path).unwrap()).map(|_| ())
        };
        for (method, path) in [
            (Method::GET, "/daemon/v1/event-bus"),
            (Method::GET, "/p/a/v1/event-bus"),
            (Method::POST, "/daemon/v1/event-bus/control"),
            (Method::POST, "/p/a/v1/event-bus/ack"),
        ] {
            for site in ["cross-site", "same-site"] {
                assert_eq!(
                    bus(method.clone(), path, Some(site)),
                    Err(StatusCode::FORBIDDEN),
                    "{method} {path} {site}"
                );
            }
            for site in [Some("same-origin"), Some("none"), None] {
                assert_eq!(
                    bus(method.clone(), path, site),
                    Ok(()),
                    "{method} {path} {site:?}"
                );
            }
        }
    }

    #[test]
    fn project_cookie_signature_cannot_reveal_bearer_or_change_project() {
        let value = project_cookie_value("project-a", "installation-credential");
        assert!(!value.contains("installation-credential"));
        assert!(cookie_value_authorizes(
            &value,
            "installation-credential",
            "/p/project-a/v1/event-bus"
        ));
        assert!(!cookie_value_authorizes(
            &value,
            "installation-credential",
            "/daemon/v1/event-bus"
        ));
        let changed = value.replace("project-a", "project-b");
        assert!(!cookie_value_authorizes(
            &changed,
            "installation-credential",
            "/p/project-b/v1/event-bus"
        ));
    }

    #[test]
    fn project_cookie_from_headers_converts_global_cookie_to_project_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "refact_daemon_auth=secret-token".parse().unwrap(),
        );

        assert_eq!(
            project_cookie_from_headers(&headers, "project-a", "secret-token").as_deref(),
            Some(project_cookie_value("project-a", "secret-token").as_str())
        );
        assert_eq!(
            project_cookie_from_headers(&headers, "project-a", "wrong"),
            None
        );
    }

    #[test]
    fn project_cookie_from_headers_rejects_multiple_authorization_headers() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::AUTHORIZATION,
            "Bearer secret-token".parse().unwrap(),
        );
        headers.append(
            header::AUTHORIZATION,
            "Bearer secret-token".parse().unwrap(),
        );

        assert_eq!(
            project_cookie_from_headers(&headers, "project-a", "secret-token"),
            None
        );
    }

    #[test]
    fn hooks_auth_policy_allows_no_token_on_loopback_only() {
        let loopback = DaemonConfig {
            bind: "127.0.0.1".to_string(),
            hooks: crate::daemon::config::HooksConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let wildcard = DaemonConfig {
            hooks: crate::daemon::config::HooksConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let tokenized = DaemonConfig {
            hooks: crate::daemon::config::HooksConfig {
                enabled: true,
                token: Some("hook-secret".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(hooks_unauthenticated_allowed_for_bind("127.0.0.1"));
        assert!(hooks_unauthenticated_allowed_for_bind("::1"));
        assert!(!hooks_unauthenticated_allowed_for_bind("0.0.0.0"));
        assert!(validate_hooks_auth_policy(&loopback, "127.0.0.1".parse().unwrap()).is_ok());
        assert!(validate_hooks_auth_policy(&tokenized, "0.0.0.0".parse().unwrap()).is_ok());
        assert!(validate_hooks_auth_policy(&wildcard, "0.0.0.0".parse().unwrap()).is_err());
    }

    #[test]
    fn query_without_daemon_token_removes_only_daemon_token() {
        assert_eq!(
            query_without_daemon_token(Some("a=1&daemon_token=secret&b=2")),
            Some("a=1&b=2".to_string())
        );
        assert_eq!(
            query_without_daemon_token(Some("a=1&d%61emon_token=secret&b=2")),
            Some("a=1&b=2".to_string())
        );
        assert_eq!(
            query_without_daemon_token(Some("daemon_token=secret")),
            None
        );
        assert_eq!(query_without_daemon_token(None), None);
    }

    #[test]
    fn redact_daemon_query_token_hides_query_values() {
        let redacted = redact_daemon_query_token(
            "GET http://x/p/a/v1?daemon_token=secret-token&chat=1 failed",
        );
        assert!(!redacted.contains("secret-token"));
        assert!(redacted.contains("daemon_token=<redacted>&chat=1"));

        let redacted = redact_daemon_query_token(
            "GET http://x/p/a/v1?d%61emon_token=secret-token&chat=1 failed",
        );
        assert!(!redacted.contains("secret-token"));
        assert!(redacted.contains("d%61emon_token=<redacted>&chat=1"));
    }

    #[test]
    fn origin_is_trusted_ide_webview_accepts_known_webview_origins() {
        assert!(origin_is_trusted_ide_webview("http://refactai"));
        assert!(origin_is_trusted_ide_webview("https://refactai"));
        assert!(origin_is_trusted_ide_webview("HTTP://RefactAI"));
        assert!(origin_is_trusted_ide_webview(
            "vscode-webview://11112222-3333-4444-5555-666677778888"
        ));
        assert!(origin_is_trusted_ide_webview("vscode-webview://deadBEEF"));
        assert!(origin_is_trusted_ide_webview(
            "vscode-webview://0ddd89pf9tgcs7jvdpe0qs2lctosmhsfsbhj2q7ncq6jv6cq2us4"
        ));
    }

    #[test]
    fn origin_is_trusted_ide_webview_rejects_unknown_origins() {
        assert!(!origin_is_trusted_ide_webview("http://evil.example"));
        assert!(!origin_is_trusted_ide_webview("http://refactai.evil.com"));
        assert!(!origin_is_trusted_ide_webview("vscode-webview://"));
        assert!(!origin_is_trusted_ide_webview("vscode-webview://not_hex"));
        assert!(!origin_is_trusted_ide_webview("vscode-webview://abc/../x"));
        assert!(!origin_is_trusted_ide_webview("evil-webview://abcdef"));
        assert!(!origin_is_trusted_ide_webview("null"));
        assert!(!origin_is_trusted_ide_webview("http://127.0.0.1:8488"));
    }

    #[test]
    fn origin_allowed_for_loopback_or_ide_composes_loopback_and_webview() {
        assert!(origin_allowed_for_loopback_or_ide("http://127.0.0.1:8488"));
        assert!(origin_allowed_for_loopback_or_ide("http://localhost:3000"));
        assert!(origin_allowed_for_loopback_or_ide("http://refactai"));
        assert!(origin_allowed_for_loopback_or_ide(
            "vscode-webview://11112222-3333-4444-5555-666677778888"
        ));
        assert!(!origin_allowed_for_loopback_or_ide("http://evil.example"));
        assert!(!origin_allowed_for_loopback_or_ide("null"));
    }

    #[tokio::test]
    async fn enforce_rejects_untrusted_loopback_origins_and_remote_ide_origin() {
        assert_eq!(
            router_response(
                SocketAddr::from(([127, 0, 0, 1], 40000)),
                Some("http://evil.example"),
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            router_response(SocketAddr::from(([127, 0, 0, 1], 40000)), Some("null"),).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            router_response(
                SocketAddr::from(([192, 168, 1, 50], 40000)),
                Some("http://refactai"),
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn auth_matrix_public_exemptions_cover_only_status_and_static_assets() {
        assert!(is_public_request(&request("/daemon/v1/status")));
        assert!(is_public_request(&request("/dist/chat/style.css")));
        assert!(is_public_request(&request("/dist/chat/index.umd.cjs")));

        let post_status = Request::builder()
            .method(Method::POST)
            .uri("/daemon/v1/status")
            .body(Body::empty())
            .unwrap();
        assert!(!is_public_request(&post_status));

        for uri in [
            "/",
            "/picker",
            "/daemon/v1/doctor",
            "/daemon/v1/fs/browse",
            "/daemon/v1/events",
            "/daemon/v1/projects",
            "/daemon/v1/settings",
            "/daemon/v1/logs",
            "/p/project/v1/files/read",
            "/p/project/v1/files/tree",
            "/p/project/v1/git/status",
            "/p/project/v1/exec/spawn",
            "/p/project/v1/exec/abc/kill",
        ] {
            assert!(
                !is_public_request(&request(uri)),
                "{uri} must not be auth-exempt"
            );
        }
    }
}
