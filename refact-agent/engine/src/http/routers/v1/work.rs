use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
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

pub(crate) fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), WorkError> {
    let Some(expected) = app.gcx.cmdline.daemon_auth_token.as_deref() else {
        return Ok(());
    };
    let denied = || WorkError::new("unauthorized", "daemon authorization required", false);
    let token = crate::host::auth_tokens::bearer_token_from_headers(headers).ok_or_else(denied)?;
    if !expected.is_empty() && crate::host::auth_tokens::token_matches(token, expected) {
        return Ok(());
    }
    Err(denied())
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
    headers: HeaderMap,
    query: ExtractedQuery,
) -> Result<Json<serde_json::Value>, WorkError> {
    authorize(&app, &headers)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{header, HeaderValue};

    async fn app(token: Option<&str>) -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        std::sync::Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .daemon_auth_token = token.map(str::to_owned);
        (AppState::from_gcx(gcx).await, dir)
    }

    fn headers(origin: &str, token: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("192.168.0.106:8004"));
        headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        if let Some(token) = token {
            let bearer = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
            headers.insert(header::AUTHORIZATION, bearer);
        }
        headers
    }

    #[tokio::test]
    async fn standalone_engine_enforces_no_client_authorization() {
        let (app, _dir) = app(None).await;
        assert!(authorize(&app, &HeaderMap::new()).is_ok());
        for origin in ["http://192.168.0.106:8004", "https://evil.example", "null"] {
            assert!(authorize(&app, &headers(origin, None)).is_ok(), "{origin}");
        }
    }

    #[tokio::test]
    async fn daemon_token_stays_mandatory_for_managed_workers() {
        let (app, _dir) = app(Some("worker-token")).await;
        let origin = "http://127.0.0.1:8001";
        assert!(authorize(&app, &HeaderMap::new()).is_err());
        assert!(authorize(&app, &headers(origin, Some("wrong"))).is_err());
        assert!(authorize(&app, &headers(origin, Some("worker-token"))).is_ok());
    }
}
