use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{middleware, Json, Router};
use serde::de::DeserializeOwned;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;

mod clipboard;
mod context_menu;
mod copy_image;
mod dialogs;
mod downloads;
pub(in crate::http::routers::v1) mod events;
mod favicon;
mod find;
pub(crate) mod guard;
mod history;
mod tab_target;
mod uploads;

const MAX_BODY: usize = 64 * 1024;
const MAX_CHUNK_BODY: usize = 4 * 1024 * 1024 + 1024;

pub(super) fn router() -> Router<AppState> {
    let json = Router::new()
        .route("/dialog/respond", post(dialogs::dialog_respond))
        .route("/auth/respond", post(dialogs::auth_respond))
        .route("/chooser/cancel", post(uploads::cancel))
        .route("/uploads/commit", post(uploads::commit))
        .route("/uploads/abort", post(uploads::abort))
        .route("/downloads/list", post(downloads::list))
        .route("/downloads/content", get(downloads::content))
        .route("/downloads/cancel", post(downloads::cancel))
        .route("/downloads/remove", post(downloads::remove))
        .route("/downloads/fetch", post(downloads::fetch))
        .route("/find", post(find::handle))
        .route("/context_menu", post(context_menu::handle))
        .route("/clipboard/copy", post(clipboard::copy))
        .route("/clipboard/copy_image", post(copy_image::handle))
        .route("/clipboard/paste", post(clipboard::paste))
        .route("/history/suggest", post(history::suggest))
        .route("/history/list", post(history::list))
        .route("/history/delete", post(history::delete))
        .route("/events/subscribe", post(events::subscribe))
        .layer(DefaultBodyLimit::max(MAX_BODY));
    let chunk = Router::new()
        .route("/uploads/chunk", post(uploads::chunk))
        .layer(DefaultBodyLimit::max(MAX_CHUNK_BODY));
    Router::new().nest(
        "/browser/project",
        json.merge(chunk)
            .merge(uploads::begin_routes())
            .route_layer(middleware::map_response(super::no_store))
            .route("/favicon", get(favicon::get)),
    )
}

pub(super) fn error(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "detail": detail.into(), "code": code,
        })),
    )
        .into_response()
}

pub(super) fn scope_unavailable(failure: ScratchError) -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "runtime_busy",
        failure.message,
    )
}

pub(super) fn parse<T: DeserializeOwned>(bytes: Bytes) -> Result<T, Response> {
    if bytes.len() > MAX_BODY {
        return Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "Request body exceeds 64 KiB",
        ));
    }
    let data = if bytes.iter().all(u8::is_ascii_whitespace) {
        b"{}".as_slice()
    } else {
        &bytes
    };
    serde_json::from_slice(data).map_err(|e| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            format!("Invalid JSON: {e}"),
        )
    })
}
