//! The client-state server-sent-event subscription (`GET /client-state/subscribe`): the metadata
//! hub's snapshot and change feed over HTTP, resumable by `Last-Event-ID`. It is not mounted (the
//! event bus carries the client state); the client-state tests drive the hub's stream through it.

use std::time::Duration;

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::KeepAlive;
use axum::response::{IntoResponse, Response, Sse};
use axum::{routing::get, Router};

use crate::app_state::AppState;

pub fn router() -> Router<AppState> {
    Router::new().route("/client-state/subscribe", get(subscribe))
}

async fn subscribe(State(app): State<AppState>, headers: HeaderMap) -> Result<Response, Response> {
    crate::daemon_auth::authorize(&app, &headers).map_err(IntoResponse::into_response)?;
    let mut values = headers.get_all("last-event-id").iter();
    let resume = match (values.next(), values.next()) {
        (Some(value), None) => value
            .to_str()
            .ok()
            .and_then(crate::client_state::Cursor::parse),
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
