use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{rejection::BytesRejection, DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use refact_lsp::http::multiuser::has_forwarding_headers;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use crate::host::auth_tokens::browser_origin::{verify_browser_same_origin, TrustedTransport};
use crate::host::worker_forward::WORKER_FORWARD_HEADER;
use super::{secret, session, Exchange, Pairing, DEVICE_LIFETIME};

pub(super) fn wrap(pairing: &Pairing, router: Router) -> Router {
    let public = Router::new()
        .route("/_refact/pair", get(page))
        .route("/_refact/pair/claim", post(claim))
        .route("/_refact/pair/exchange", post(exchange))
        .layer(DefaultBodyLimit::max(1024))
        .layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(32)),
            boundary,
        ))
        .with_state(pairing.clone());
    router
        .layer(middleware::from_fn_with_state(
            pairing.clone(),
            session::identify,
        ))
        .merge(public)
}

pub(super) fn direct(request: &Request<Body>) -> bool {
    let headers = request.headers();
    TrustedTransport::of(request) == TrustedTransport::Https
        && !has_forwarding_headers(headers)
        && !headers.contains_key(WORKER_FORWARD_HEADER)
        && !headers.contains_key("x-refact-multiuser-caller")
        && request.uri().scheme_str().is_none_or(|s| s == "https")
        && headers.get_all(header::HOST).iter().count() == 1
        && (matches!(*request.method(), Method::GET | Method::HEAD)
            && !headers.contains_key(header::ORIGIN)
            || verify_browser_same_origin(headers, TrustedTransport::Https).is_ok())
}

pub(super) fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

fn json_request(headers: &HeaderMap) -> bool {
    let mut types = headers.get_all(header::CONTENT_TYPE).iter();
    let Some(content_type) = types.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    types.next().is_none()
        && content_type
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

async fn boundary(
    State(slots): State<Arc<Semaphore>>,
    request: Request<Body>,
    next: Next<Body>,
) -> Response {
    let headers = request.headers();
    let mut response = if !direct(&request)
        || request.uri().query().is_some()
        || headers.contains_key("x-refact-project-id")
        || headers.contains_key("x-refact-workspace-caller")
        || (request.method() == Method::POST
            && headers
                .get_all("sec-fetch-site")
                .iter()
                .any(|s| s != "same-origin"))
    {
        error(StatusCode::FORBIDDEN, "Use a direct HTTPS connection")
    } else if request.method() == Method::POST && !json_request(request.headers()) {
        error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected application/json",
        )
    } else if let Ok(_slot) = slots.try_acquire() {
        match tokio::time::timeout(Duration::from_secs(10), next.run(request)).await {
            Ok(response) => response,
            Err(_) => error(StatusCode::REQUEST_TIMEOUT, "Pairing request timed out"),
        }
    } else {
        error(StatusCode::TOO_MANY_REQUESTS, "Pairing busy")
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

async fn page() -> Response {
    let nonce = secret();
    let policy = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
         connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
    );
    (
        [
            ("content-security-policy", policy.as_str()),
            ("x-frame-options", "DENY"),
        ],
        Html(include_str!("page.html").replace("__NONCE__", &nonce)),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimPost {
    token: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExchangePost {
    id: String,
    secret: String,
}

fn parse<T: serde::de::DeserializeOwned>(
    headers: &HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Option<(String, T)> {
    let origin = url::Url::parse(headers.get(header::ORIGIN)?.to_str().ok()?).ok()?;
    Some((
        origin.origin().ascii_serialization(),
        serde_json::from_slice(&body.ok()?).ok()?,
    ))
}

async fn claim(
    State(pairing): State<Pairing>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let Some((origin, post)) = parse::<ClaimPost>(&headers, body) else {
        return error(StatusCode::BAD_REQUEST, "Invalid pairing request");
    };
    match pairing.claim(origin, &post.token, &post.name).await {
        Some(data) => Json(data).into_response(),
        None => error(
            StatusCode::FORBIDDEN,
            "Invalid or expired invitation or device name",
        ),
    }
}

async fn exchange(
    State(pairing): State<Pairing>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let Some((origin, post)) = parse::<ExchangePost>(&headers, body) else {
        return error(StatusCode::BAD_REQUEST, "Invalid pairing request");
    };
    match pairing.exchange(&origin, &post.id, &post.secret).await {
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Device storage unavailable",
        ),
        Ok(Exchange::Denied) => error(StatusCode::FORBIDDEN, "Pairing failed or expired"),
        Ok(Exchange::Waiting) => {
            (StatusCode::ACCEPTED, Json(json!({"pending":true}))).into_response()
        }
        Ok(Exchange::Paired(token)) => {
            let mut cookie = HeaderValue::from_str(&format!(
                "{}={token}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={}",
                pairing.cookie,
                DEVICE_LIFETIME.as_secs(),
            ))
            .expect("ASCII device cookie");
            cookie.set_sensitive(true);
            ([(header::SET_COOKIE, cookie)], Json(json!({"paired":true}))).into_response()
        }
    }
}
