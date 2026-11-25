use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use crate::app_state::AppState;
use crate::coordination::error::WorkError;
use crate::coordination::scope;
use crate::coordination::types::OverviewScope;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkQuery {
    pub chat_id: Option<String>,
    pub scope: Option<OverviewScope>,
    pub path: Option<String>,
    pub states: Option<String>,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

impl IntoResponse for WorkError {
    fn into_response(self) -> Response {
        let status = match self.code {
            "unauthorized" => StatusCode::UNAUTHORIZED,
            "scope_denied" => StatusCode::FORBIDDEN,
            "not_found_or_not_visible" => StatusCode::NOT_FOUND,
            "invalid_argument" | "invalid_cursor" => StatusCode::BAD_REQUEST,
            "cursor_expired" => StatusCode::CONFLICT,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, Json(self)).into_response()
    }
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
    if crate::daemon::auth::origin_is_trusted_ide_webview(origin) {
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

pub(crate) fn authorize(
    app: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<(), WorkError> {
    let denied = || {
        WorkError::new(
            "unauthorized",
            "daemon authorization or trusted local transport required",
            false,
        )
    };
    if let Some(expected) = app.gcx.cmdline.daemon_auth_token.as_deref() {
        let token = crate::daemon::auth::bearer_token_from_headers(headers).ok_or_else(denied)?;
        if !expected.is_empty() && crate::daemon::auth::token_matches(token, expected) {
            return Ok(());
        }
        return Err(denied());
    }
    let bind = crate::http::resolve_http_bind_addr(
        app.gcx.cmdline.http_host.as_deref(),
        app.gcx.cmdline.inside_container,
        app.gcx.cmdline.http_port,
    )
    .map_err(|_| denied())?;
    if !bind.ip().is_loopback() || !peer.is_some_and(|peer| peer.ip().is_loopback()) {
        return Err(denied());
    }
    if headers.get(header::ORIGIN).is_some_and(|origin| {
        origin
            .to_str()
            .ok()
            .is_none_or(|origin| !crate::daemon::auth::origin_allowed_for_loopback_or_ide(origin))
    }) {
        return Err(denied());
    }
    Ok(())
}

async fn caller(app: &AppState, query: &WorkQuery) -> Result<scope::WorkCaller, WorkError> {
    match &query.chat_id {
        None => scope::operator_caller(app).await,
        Some(id) => {
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get(id)
                .cloned()
                .ok_or_else(WorkError::not_visible)?;
            let model = session
                .try_lock()
                .map_err(|_| WorkError::unavailable())?
                .thread
                .model
                .clone();
            scope::model_caller(app, id, &model).await
        }
    }
}

type ExtractedQuery = Result<Query<WorkQuery>, axum::extract::rejection::QueryRejection>;

/// Deletion control for recorded file provenance: forget one authorized path,
/// or everything this project recorded when no path is given.
pub async fn forget_provenance(
    State(app): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    query: ExtractedQuery,
) -> Result<Json<serde_json::Value>, WorkError> {
    authorize(&app, &headers, peer.map(|p| p.0))?;
    let Query(query) = query.map_err(|_| WorkError::invalid("invalid Work query"))?;
    if query.states.is_some() || query.scope.is_some() || query.cursor.is_some() {
        return Err(WorkError::invalid(
            "forgetting provenance only accepts chat_id and path",
        ));
    }
    let caller = caller(&app, &query).await?;
    let file_key = match &query.path {
        Some(path) => {
            Some(crate::file_activity::resolve_key(&scope::resolve_path(path, &caller)?).0)
        }
        None => None,
    };
    let removed = crate::coordination::file_provenance::forget(file_key.as_deref())
        .await
        .map_err(|_| WorkError::unavailable())?;
    Ok(Json(serde_json::json!({ "removed": removed })))
}
