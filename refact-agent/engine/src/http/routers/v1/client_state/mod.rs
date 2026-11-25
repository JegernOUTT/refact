mod hub;
mod indexing_refresh;
mod projection;
pub(crate) mod refresh;

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::KeepAlive;
use axum::response::{IntoResponse, Response, Sse};
use axum::{routing::get, Router};

use crate::app_state::AppState;

pub(crate) use hub::{ClientStateHub, Section, SectionUpdate};
pub(crate) use indexing_refresh::INDEXING_REFRESH_PATH;

pub(crate) fn indexing_refresh_router() -> Router<AppState> {
    indexing_refresh::router()
}
pub(crate) use projection::{CapsMetadata, IndexingMetadata, IndexingState, ModesMetadata};
pub(crate) use refresh::MetadataRefresh;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/client-state/subscribe", get(subscribe))
}

async fn subscribe(
    State(app): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    super::work::authorize(&app, &headers, peer.map(|p| p.0))
        .map_err(IntoResponse::into_response)?;
    let mut values = headers.get_all("last-event-id").iter();
    let resume = match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok().and_then(hub::Cursor::parse),
        _ => None,
    };
    let stream = app.runtime.client_state.subscribe(resume).ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "metadata stream unavailable",
        )
            .into_response()
    })?;
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

#[cfg(test)]
mod tests;
