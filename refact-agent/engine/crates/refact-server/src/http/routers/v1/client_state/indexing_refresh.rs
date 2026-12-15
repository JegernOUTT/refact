use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::post, Extension, Router};
use hyper::body::HttpBody;
use parking_lot::Mutex;
use tokio::time::Instant;

use crate::app_state::AppState;

const ROUTE: &str = "/indexing/refresh";
pub const INDEXING_REFRESH_PATH: &str = "/v1/indexing/refresh";
const COOLDOWN: Duration = Duration::from_secs(2);

#[derive(Default)]
struct RefreshLimit(Mutex<Option<Instant>>);

impl RefreshLimit {
    fn claim(&self) -> Result<(), Duration> {
        let mut next = self.0.lock();
        let now = Instant::now();
        if let Some(remaining) = next.and_then(|deadline| deadline.checked_duration_since(now)) {
            if !remaining.is_zero() {
                return Err(remaining);
            }
        }
        *next = Some(now + COOLDOWN);
        Ok(())
    }
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route(ROUTE, post(refresh))
        .layer(Extension(Arc::new(RefreshLimit::default())))
}

async fn refresh(
    State(app): State<AppState>,
    Extension(limit): Extension<Arc<RefreshLimit>>,
    request: Request<Body>,
) -> Response {
    let mut response = match super::super::work::authorize(&app, request.headers()) {
        Err(error) => error.into_response(),
        Ok(()) if !request.body().is_end_stream() => (
            StatusCode::BAD_REQUEST,
            "indexing status refresh requires an empty body",
        )
            .into_response(),
        Ok(()) => match limit.claim() {
            Err(remaining) => (
                StatusCode::TOO_MANY_REQUESTS,
                [(
                    header::RETRY_AFTER,
                    (remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)).to_string(),
                )],
                "indexing status refresh rate limited",
            )
                .into_response(),
            Ok(()) if app.runtime.client_state.request_indexing_refresh() => {
                app.gcx.file_index.notify_status_changed();
                StatusCode::ACCEPTED.into_response()
            }
            Ok(()) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "indexing status producer unavailable",
            )
                .into_response(),
        },
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;
    use axum::http::Method;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    const TOKEN: &str = "test-indexing-refresh-token";

    async fn test_app(token: Option<&str>) -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let inner = Arc::get_mut(&mut gcx).unwrap();
        inner.cmdline.daemon_auth_token = token.map(str::to_owned);
        (AppState::from_gcx(gcx).await, dir)
    }

    async fn request(
        router: &Router,
        method: Method,
        path: &str,
        token: Option<&str>,
        peer: &str,
        origin: Option<&str>,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        let mut request = request.body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        router.clone().oneshot(request).await.unwrap()
    }

    async fn post(router: &Router) -> Response {
        request(
            router,
            Method::POST,
            ROUTE,
            Some(TOKEN),
            "127.0.0.1:7",
            None,
        )
        .await
    }

    async fn payload(response: Response) -> Value {
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_only_acknowledges_and_queues_one_measurement_per_cooldown() {
        let (app, _dir) = test_app(Some(TOKEN)).await;
        let hub = &app.runtime.client_state;
        let router = router().with_state(app.clone());

        let (first, second) = tokio::join!(post(&router), post(&router));
        let (accepted, limited) = if first.status() == StatusCode::ACCEPTED {
            (first, second)
        } else {
            (second, first)
        };
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);
        assert_eq!(
            accepted.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert!(hyper::body::to_bytes(accepted.into_body())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.headers()[header::RETRY_AFTER], "2");
        tokio::time::timeout(Duration::from_millis(1), hub.wait_for_indexing_refresh())
            .await
            .expect("accepted request must notify the indexing producer");
        assert!(
            tokio::time::timeout(Duration::from_millis(1), hub.wait_for_indexing_refresh())
                .await
                .is_err()
        );
        tokio::time::advance(COOLDOWN).await;
        assert_eq!(post(&router).await.status(), StatusCode::ACCEPTED);
        assert_eq!(
            request(
                &router,
                Method::POST,
                "/client-state/indexing/refresh",
                Some(TOKEN),
                "127.0.0.1:7",
                None
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn unauthorized_and_wrong_method_do_not_spend_the_refresh_budget() {
        let (app, _dir) = test_app(Some(TOKEN)).await;
        let router = router().with_state(app);
        for token in [None, Some("wrong-token")] {
            let response = request(&router, Method::POST, ROUTE, token, "127.0.0.1:7", None).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
            assert_eq!(payload(response).await["code"], "unauthorized");
        }
        let response = request(
            &router,
            Method::GET,
            ROUTE,
            Some(TOKEN),
            "127.0.0.1:7",
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let upload = Request::post(ROUTE)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::from("unexpected"))
            .unwrap();
        let response = router.clone().oneshot(upload).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = post(&router).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn standalone_refresh_needs_no_credentials_from_any_peer_or_origin() {
        let (app, _dir) = test_app(None).await;
        for (peer, origin) in [
            ("192.0.2.1:7", None),
            ("127.0.0.1:7", Some("https://untrusted.example")),
            ("192.0.2.1:7", Some("http://devbox.lan:8001")),
        ] {
            let router = router().with_state(app.clone());
            assert_eq!(
                request(&router, Method::POST, ROUTE, None, peer, origin)
                    .await
                    .status(),
                StatusCode::ACCEPTED,
                "{peer} {origin:?}"
            );
        }
    }
}
