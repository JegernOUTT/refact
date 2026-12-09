use axum::body::Bytes;
use axum::extract::{rejection::BytesRejection, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::app_state::AppState;
use crate::integrations::browser_shell::history::{ordered_delete, Delete, HistoryStore};

type Body = Result<Bytes, BytesRejection>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suggest {
    q: String,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    q: Option<String>,
    before_ms: Option<u64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DeleteRequest {
    Urls(Urls),
    Range(Range),
    All(All),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Urls {
    urls: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    from_ms: u64,
    to_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct All {
    all: bool,
}

fn invalid(detail: &str) -> Response {
    super::error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", detail)
}

fn parse<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    super::parse(
        body.map_err(|err| super::error(err.status(), "invalid_request", err.body_text()))?,
    )
}

async fn query<T: Serialize + Send + 'static>(
    app: AppState,
    empty: T,
    op: impl FnOnce(HistoryStore) -> Result<T, String> + Send + 'static,
) -> Response {
    with_profile(app, move |profile| {
        if !HistoryStore::exists(&profile) {
            return Ok(empty);
        }
        op(HistoryStore::open(&profile)?)
    })
    .await
}

async fn with_profile<T: Serialize + Send + 'static>(
    app: AppState,
    op: impl FnOnce(std::path::PathBuf) -> Result<T, String> + Send + 'static,
) -> Response {
    let scope = match super::super::scope(&app).await {
        Ok(scope) => scope,
        Err(e) => return super::scope_unavailable(e),
    };
    let profile = scope.profile_dir(&app.gcx.cache_dir);
    match tokio::task::spawn_blocking(move || op(profile)).await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(error)) => {
            tracing::warn!("Browser history unavailable: {error}");
            unavailable()
        }
        Err(error) => {
            tracing::warn!("Browser history query failed: {error}");
            unavailable()
        }
    }
}

fn unavailable() -> Response {
    super::error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "invalid_request",
        "Browser history is unavailable",
    )
}

pub(super) async fn suggest(State(app): State<AppState>, body: Body) -> Response {
    let Suggest {
        q,
        limit,
    } = match parse(body) {
        Ok(body) => body,
        Err(e) => return e,
    };
    let limit = limit.unwrap_or(8);
    if !(1..=12).contains(&limit) || q.chars().count() > 512 {
        return invalid("Expected a query of at most 512 characters and a limit of 1..12");
    }
    query(app, json!({"items": []}), move |db| {
        Ok(json!({"items": db.suggest(&q, limit)?}))
    })
    .await
}

pub(super) async fn list(State(app): State<AppState>, body: Body) -> Response {
    let List {
        q,
        before_ms,
        limit,
    } = match parse(body) {
        Ok(body) => body,
        Err(e) => return e,
    };
    let limit = limit.unwrap_or(50);
    if !(1..=200).contains(&limit) || q.as_ref().is_some_and(|q| q.chars().count() > 512) {
        return invalid("Expected a query of at most 512 characters and a limit of 1..200");
    }
    query(
        app,
        json!({"items": [], "next_before_ms": null}),
        move |db| Ok(json!(db.list(q.as_deref(), before_ms, limit)?)),
    )
    .await
}

pub(super) async fn delete(State(app): State<AppState>, body: Body) -> Response {
    let request = match parse(body) {
        Ok(body) => body,
        Err(e) => return e,
    };
    let delete = match request {
        DeleteRequest::Urls(Urls {
            urls,
        }) if urls.iter().all(|url| url.chars().count() <= 8192) => Delete::Urls(urls),
        DeleteRequest::Range(Range {
            from_ms,
            to_ms,
        }) if from_ms <= to_ms && to_ms <= i64::MAX as u64 => Delete::Range {
            from_ms,
            to_ms,
        },
        DeleteRequest::All(All {
            all: true,
        }) => Delete::All,
        _ => return invalid("Expected bounded URLs, an ordered range, or all:true"),
    };
    with_profile(app, move |profile| {
        Ok(json!({"deleted": ordered_delete(&profile, delete)?}))
    })
    .await
}
