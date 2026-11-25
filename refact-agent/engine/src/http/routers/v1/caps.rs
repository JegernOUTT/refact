use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::caps::model_caps;
use crate::app_state::AppState;

pub(crate) async fn handle_v1_caps_refresh(
    State(app): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Response {
    if !super::work::protected_origin_allowed(&headers) {
        return (StatusCode::FORBIDDEN, "origin denied").into_response();
    }
    if let Err(error) = super::work::authorize(&app, &headers, peer.map(|peer| peer.0)) {
        return error.into_response();
    }
    let Ok(_refresh) = app.gcx.client_state_refresh.explicit_caps_refresh.try_lock() else {
        return (StatusCode::TOO_MANY_REQUESTS, "capabilities refresh in progress").into_response();
    };
    match model_caps::get_model_caps(app.gcx.clone(), true).await {
        Ok(_) => {
            crate::providers::http::invalidate_caps(app.gcx.clone()).await;
            (StatusCode::ACCEPTED, [(header::CACHE_CONTROL, "no-store")]).into_response()
        }
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "capabilities refresh unavailable").into_response(),
    }
}
