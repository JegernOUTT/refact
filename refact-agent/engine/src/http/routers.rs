use axum::extract::DefaultBodyLimit;
use axum::Router;
use axum::routing::get;
use tower_http::cors::CorsLayer;

use crate::app_state::AppState;
use crate::http::GuiPublicOriginCandidates;
use crate::http::handler_404;
use crate::providers::http::handle_openai_codex_auth_callback;

pub mod gui;
pub mod info;
pub mod v1;

pub fn make_refact_http_server(app_state: AppState) -> Router {
    let router = Router::new()
        .nest("/v1", v1::make_v1_router(app_state.clone()))
        .route("/build_info", get(info::handle_info))
        .route("/auth/callback", get(handle_openai_codex_auth_callback))
        .route("/", get(gui::handle_gui_index))
        .route("/index.html", get(gui::handle_gui_index))
        .route("/favicon.ico", get(gui::handle_favicon))
        .route("/dist/chat/*path", get(gui::handle_gui_asset))
        .fallback(handler_404)
        .layer(axum::Extension(GuiPublicOriginCandidates::default()))
        .layer(DefaultBodyLimit::max(2usize.pow(20) * 15)); // new limit of payload 15MB(default: 2MB)
    cross_origin(router).with_state(app_state)
}

/// Lets any origin call `router`. `CorsLayer` replaces the `Vary` a handler set with its own
/// names, so the layer outside it puts back the `Accept-Encoding` GUI assets vary by.
fn cross_origin<S: Clone + Send + Sync + 'static>(router: Router<S>) -> Router<S> {
    router
        .layer(CorsLayer::very_permissive())
        .layer(axum::middleware::from_fn(gui::vary_by_encoding))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use axum::response::Response;
    use tower::ServiceExt;

    use super::*;

    fn vary(response: &Response) -> Vec<String> {
        response
            .headers()
            .get_all(header::VARY)
            .iter()
            .flat_map(|value| value.to_str().unwrap().split(','))
            .map(|name| name.trim().to_ascii_lowercase())
            .collect()
    }

    #[tokio::test]
    async fn gui_assets_keep_vary_accept_encoding_through_cors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.js");
        std::fs::write(&file, "export const app = 1;\n".repeat(100)).unwrap();
        let router: Router = cross_origin(
            Router::new()
                .route(
                    "/dist/chat/*path",
                    get(move |headers: HeaderMap| {
                        let file = file.clone();
                        async move {
                            gui::file_asset_response("dist/chat/vary-fixture.js", &file, &headers)
                                .unwrap()
                        }
                    }),
                )
                .route("/build_info", get(|| async { "ok" })),
        );
        let origin = "http://127.0.0.1:8001";
        let send = |uri: &str, etag: Option<&str>| {
            let mut request = Request::builder()
                .uri(uri)
                .header(header::ORIGIN, origin)
                .header(header::ACCEPT_ENCODING, "gzip");
            if let Some(etag) = etag {
                request = request.header(header::IF_NONE_MATCH, etag);
            }
            router.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        let cors = [
            "origin",
            "access-control-request-method",
            "access-control-request-headers",
        ];
        let asset = [cors[0], cors[1], cors[2], "accept-encoding"];

        let fresh = send("/dist/chat/app.js", None).await.unwrap();
        assert_eq!(fresh.status(), StatusCode::OK);
        assert_eq!(fresh.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(fresh.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
        assert_eq!(vary(&fresh), asset);
        let etag = fresh.headers()[header::ETAG].to_str().unwrap().to_owned();
        let cached = send("/dist/chat/app.js", Some(&etag)).await.unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::ETAG], etag.as_str());
        assert_eq!(vary(&cached), asset);
        // Every other response keeps exactly the names CORS sets.
        let other = send("/build_info", None).await.unwrap();
        assert_eq!(vary(&other), cors);
    }
}
