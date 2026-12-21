use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use refact_auth_core::{AccountStore, AccountStoreError, ProjectId};
use refact_lsp::host::auth_tokens::browser_origin::{verify_browser_same_origin, TrustedTransport};
use refact_lsp::http::multiuser::RequestIdentity;
use refact_runtime_api::caller::{AccountRole, Caller, MultiUserMode};

use super::{auth, proxy, state::DaemonState};

pub(super) fn open_accounts(path: PathBuf) -> Result<(Arc<AccountStore>, bool), AccountStoreError> {
    let accounts = AccountStore::new(path)?;
    let enabled = accounts.state()?.mode() == refact_auth_core::MultiUserMode::On;
    Ok((Arc::new(accounts), enabled))
}

pub(super) fn refusal(status: StatusCode) -> Response {
    let code = match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::BAD_REQUEST => "bad_request",
        _ => "unavailable",
    };
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"code":code})),
    )
        .into_response()
}

pub(super) fn sensitive_log_line(state: &DaemonState, line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "authorization",
        "cookie",
        "token",
        "secret",
        "password",
        "api_key",
        "api-key",
        "device_code",
        "oauth",
        "refact_session",
        "/auth/",
        "/join/",
        "/share/",
        "/shared/",
        "/reset/",
        "/invite/",
    ]
    .iter()
    .any(|word| lower.contains(word))
        || [
            state.auth_token.as_deref(),
            state.config.auth.password.as_deref(),
            state.config.hooks.token.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| !value.is_empty() && line.contains(value))
        || line
            .split(|ch: char| !ch.is_ascii_hexdigit())
            .any(|word| word.len() == 64)
}

pub(super) fn is_member(identity: &RequestIdentity) -> bool {
    matches!(&identity.caller, Caller::Account(user) if user.role == AccountRole::User)
}

pub(super) fn api_path(path: &str) -> Option<&str> {
    if let Some(project) = path.strip_prefix("/p/") {
        let (_, tail) = project.split_once('/')?;
        return tail.strip_prefix("v1/");
    }
    path.strip_prefix("/v1/")
        .or_else(|| path.strip_prefix("/daemon/v1/"))
}

pub(super) fn access_mutation(path: &str, method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && api_path(path)
            .is_some_and(|api| matches!(api.split('/').next(), Some("auth" | "access" | "users")))
}

fn link(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|code| {
        !code.is_empty()
            && code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

pub(super) fn shared_view(api: &str, method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD) && link(api, "shared/")
}

fn public_auth(api: &str, method: &Method) -> bool {
    match *method {
        Method::GET | Method::HEAD => {
            api == "auth/whoami" || link(api, "auth/invite/") || link(api, "auth/reset/")
        }
        Method::POST => {
            matches!(api, "auth/login" | "auth/logout")
                || link(api, "auth/invite/")
                || link(api, "auth/reset/")
        }
        _ => false,
    }
}

fn admin_control(api: &str) -> bool {
    matches!(
        api,
        "doctor" | "logs" | "event-bus" | "event-bus/control" | "event-bus/ack"
    ) || api
        .strip_prefix("projects/")
        .and_then(|tail| tail.split_once('/'))
        .is_some_and(|(project, action)| {
            !project.is_empty() && matches!(action, "pin" | "restart" | "stop")
        })
}

pub(super) async fn authorize(
    state: &DaemonState,
    identity: &mut RequestIdentity,
    path: &str,
    method: &Method,
    headers: &HeaderMap,
    transport: TrustedTransport,
) -> Result<(), StatusCode> {
    let enabled = identity.mode == MultiUserMode::On;
    let project = auth::requested_project_id(path);
    let api = api_path(path).unwrap_or_default();
    let reading = matches!(*method, Method::GET | Method::HEAD);
    let account = matches!(identity.caller, Caller::Account(_));
    let owner = identity.caller == Caller::Owner;
    identity.disable_allowed =
        state.public_ip().is_loopback() || auth::daemon_lan_auth_ok(&state.config);
    if project.is_none() {
        identity.setup_allowed = false;
        identity.resume_allowed = false;
    }
    let users = api == "users" || api.starts_with("users/");
    let auth_api = api.starts_with("auth/");
    if !enabled && (users || (auth_api && !matches!(api, "auth/whoami" | "auth/enable"))) {
        return Err(StatusCode::NOT_FOUND);
    }
    if enabled
        && reading
        && (path == "/"
            || path == "/daemon/v1/status"
            || path.starts_with("/dist/chat/")
            || auth::is_project_index_path(path))
    {
        return Ok(());
    }
    let shared = project.is_some() && shared_view(api, method);
    let public = public_auth(api, method) || shared;
    if !public && identity.caller == Caller::Unauthenticated {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let ide = owner
        && reading
        && api == "auth/whoami"
        && headers.get_all(header::ORIGIN).iter().count() == 1
        && headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .is_some_and(auth::origin_is_trusted_ide_webview);
    if !shared
        && (auth_api || users || account)
        && (!reading || headers.contains_key(header::ORIGIN))
        && !ide
    {
        verify_browser_same_origin(headers, transport).map_err(|_| StatusCode::FORBIDDEN)?;
    }
    if (api == "auth/disable" && !identity.disable_allowed)
        || (api == "auth/enable" && !(identity.setup_allowed || identity.resume_allowed))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if !enabled {
        return Ok(());
    }
    if (users
        || api == "auth/disable"
        || api == "shares"
        || api.starts_with("shares/")
        || api.starts_with("access/"))
        && identity.actor().is_none()
    {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(id) = project {
        let key = ProjectId::parse(id).ok_or(StatusCode::NOT_FOUND)?;
        let entry = state
            .projects
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?;
        identity.project = Some(key);
        identity.root = Some(entry.root);
        identity.mount = format!("/p/{id}/");
        let batched = *method == Method::POST && api == "event-bus/control";
        if is_member(identity)
            && !batched
            && (!public || api == "auth/whoami")
            && !proxy::check_access(state, id, identity, headers, &[], &[])
                .await?
                .project
        {
            return Err(StatusCode::FORBIDDEN);
        }
        return Ok(());
    }
    if public || owner || (path == "/picker" && reading) {
        return Ok(());
    }
    if identity.actor().is_some() && (users || api == "auth/disable" || admin_control(api)) {
        return Ok(());
    }
    Err(StatusCode::FORBIDDEN)
}
