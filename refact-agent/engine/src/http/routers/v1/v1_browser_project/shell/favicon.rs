use std::time::Duration;

use axum::extract::{rejection::QueryRejection, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use refact_browser::shell::favicon::{self, Image};
use serde::Deserialize;

use crate::app_state::AppState;
use crate::integrations::browser_runtime::{
    project_browser::find_project_runtime, runtime_owner_record,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FaviconQuery {
    runtime_id: String,
    tab_id: String,
    #[serde(rename = "rev")]
    _revision: u64,
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
}

pub(super) async fn get(
    State(app): State<AppState>,
    query: Result<Query<FaviconQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) if valid_id(&query.runtime_id) && valid_id(&query.tab_id) => query,
        _ => {
            return super::error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request",
                "Invalid favicon query",
            )
        }
    };
    let scope = match super::super::scope(&app).await {
        Ok(scope) => scope,
        Err(e) => return super::scope_unavailable(e),
    };
    let owner = match tokio::time::timeout(
        Duration::from_millis(150),
        find_project_runtime(&app, &scope),
    )
    .await
    {
        Ok(Some((id, _))) if id == query.runtime_id => {
            runtime_owner_record(&id).filter(|record| record.is_current_generation())
        }
        Ok(_) => None,
        Err(_) => {
            return super::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "runtime_busy",
                "Browser runtime registry is busy; retry the favicon request",
            )
        }
    };
    let Some(owner) = owner else {
        return super::error(
            StatusCode::CONFLICT,
            "stale_runtime",
            "Browser runtime has changed",
        );
    };
    let epoch = owner.connection_epoch();
    let exists = owner
        .shell_events()
        .is_some_and(|events| events.tab(&query.tab_id).is_some());
    let image = favicon::get(&owner, &query.tab_id);
    if !owner.is_connection_epoch(epoch) {
        return super::error(
            StatusCode::CONFLICT,
            "stale_runtime",
            "Browser runtime has changed",
        );
    }
    if !exists {
        return super::error(StatusCode::GONE, "tab_gone", "Browser tab is gone");
    }
    match image {
        Some(image) => image_response(image),
        None => super::error(StatusCode::NOT_FOUND, "no_favicon", "Tab has no favicon"),
    }
}

fn image_response(image: Image) -> Response {
    let mut response = (
        [
            (header::CONTENT_TYPE, image.content_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "private, max-age=86400"),
        ],
        image.bytes.to_vec(),
    )
        .into_response();
    if image.content_type == "image/svg+xml" {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            "sandbox; default-src 'none'".parse().unwrap(),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_sandboxes_svg_and_sets_exact_cache_headers() {
        for content_type in ["image/png", "image/svg+xml"] {
            let image = Image {
                content_type,
                bytes: (&b"icon"[..]).into(),
            };
            let response = image_response(image);
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], content_type);
            assert_eq!(
                response.headers()[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff"
            );
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, max-age=86400"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_SECURITY_POLICY)
                    .and_then(|h| h.to_str().ok()),
                (content_type == "image/svg+xml").then_some("sandbox; default-src 'none'")
            );
        }
    }
}
