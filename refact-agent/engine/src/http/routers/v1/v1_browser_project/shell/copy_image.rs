use std::sync::atomic::Ordering;

use axum::body::Bytes;
use axum::extract::{rejection::BytesRejection, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use refact_browser::shell::copy_image::{self, CopyImageError};
use refact_browser::shell::journal::HumanActivityKind;
use refact_browser::tab_gate::CaptureState;
use serde::Deserialize;

use super::super::{coordinate_capture_state, stale_frame};
use super::tab_target::{confirm_current, resolve, shutting_down, take_input_gate};
use crate::app_state::AppState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopyImageBody {
    runtime_id: String,
    tab_id: String,
    menu_token: String,
    spatial_revision: String,
}

fn image_error(error: CopyImageError) -> Response {
    match error {
        CopyImageError::StaleFrame => stale_frame().into_response(),
        CopyImageError::TooLarge => super::error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "image_too_large",
            "The image exceeds the 16 MiB copy limit",
        ),
        CopyImageError::Unsupported => super::error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_image",
            "The image is not a supported HTTP(S) raster image",
        ),
        CopyImageError::FetchFailed => super::error(
            StatusCode::BAD_GATEWAY,
            "image_fetch_failed",
            "The browser could not load the image for the clipboard",
        ),
    }
}

pub(super) async fn handle(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(error) => return super::error(error.status(), "invalid_request", error.body_text()),
    };
    let body = match super::parse::<CopyImageBody>(bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let target = match resolve(&app, &body.runtime_id, &body.tab_id).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let gate = match take_input_gate(&app, &target, "the image was not fetched").await {
        Ok(gate) => gate,
        Err(response) => return response,
    };
    let current = || {
        target.ownership.is_connection_epoch(target.fence.epoch)
            && gate.guard.accepts_spatial(&body.spatial_revision)
            && coordinate_capture_state(&gate.guard, true) == CaptureState::Clear
    };
    if !current() {
        return image_error(CopyImageError::StaleFrame);
    }
    let hit = match copy_image::take(
        &target.ownership,
        target.fence.epoch,
        &target.tab_id,
        &body.spatial_revision,
        &body.menu_token,
    ) {
        Ok(hit) => hit,
        Err(error) => return image_error(error),
    };
    let stopping = || app.runtime.shutdown_flag.load(Ordering::Relaxed);
    let copied = tokio::task::block_in_place(|| {
        copy_image::fetch(&target.tab, &target.world, hit, current, stopping)
    });
    if stopping() {
        return shutting_down();
    }
    if let Err(response) = confirm_current(&target, "; the image was not copied").await {
        return response;
    }
    if !current() {
        return image_error(CopyImageError::StaleFrame);
    }
    let (mime, bytes) = match copied {
        Ok(copied) => copied,
        Err(error) => return image_error(error),
    };
    target
        .ownership
        .shell_journal()
        .record_human(&target.tab_id, HumanActivityKind::Clipboard);
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use axum::body::Body;
    use axum::extract::{ConnectInfo, Path, State};
    use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
    use axum::response::{Html, IntoResponse, Response};
    use axum::{routing::get, Router};
    use base64::Engine;
    use hyper::body::to_bytes;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::super::super::tests::{eval_string, gate_of, open_served_tab, post, LiveProject};
    use super::super::tab_target::support::{router, send};

    const ROUTE: &str = "clipboard/copy_image";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_image_rejects_a_client_url_before_looking_up_the_browser() {
        let (_app, _project, router) = router().await;
        let body = json!({"runtime_id":"r", "tab_id":"t", "menu_token":"m", "spatial_revision":"1", "url":"http://example.test/image.png"});
        let (status, data) = send(&router, ROUTE, body.to_string().into_bytes()).await;
        assert_eq!(
            (status, data["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_image_checks_origin_before_parsing_the_request() {
        let (_app, _project, router) = router().await;
        let response = request(
            &router,
            [
                (header::ORIGIN, "https://evil.example"),
                (
                    header::HeaderName::from_static("sec-fetch-site"),
                    "cross-site",
                ),
            ],
            Body::from("not-json"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(json_body(response).await["code"], "untrusted_caller");
    }

    async fn request<const N: usize>(
        router: &Router,
        headers: [(header::HeaderName, &str); N],
        body: Body,
    ) -> Response {
        let mut request = Request::post(format!("/v1/browser/project/{ROUTE}"))
            .header(header::HOST, "127.0.0.1:8463")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo(
                "127.0.0.1:62841".parse::<std::net::SocketAddr>().unwrap(),
            ));
        for (name, value) in headers {
            request = request.header(name, value);
        }
        router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn json_body(response: Response) -> Value {
        serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap()
    }

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNYeOYHAAR3AmYCVkhWAAAAAElFTkSuQmCC";
    const IMAGE_LIMIT: usize = 16 * 1024 * 1024;

    fn png() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(PNG)
            .unwrap()
    }

    fn fixture_page() -> Response {
        let mut response = Html(
            "<!doctype html><title>Image fixture</title>\
            <img id='good' style='width:64px;height:48px' src='/image/good'>\
            <img id='fake' style='width:64px;height:48px' src='/image/fake'>\
            <img id='large' style='width:64px;height:48px' src='/image/large'>",
        )
        .into_response();
        response.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_static("copy-fixture=private; HttpOnly; SameSite=Strict; Path=/"),
        );
        response
    }

    async fn fixture_image(
        State(requests): State<Arc<AtomicUsize>>,
        Path(kind): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        requests.fetch_add(1, Ordering::SeqCst);
        let (mime, bytes) = match kind.as_str() {
            "good"
                if headers.get(header::COOKIE).and_then(|v| v.to_str().ok())
                    == Some("copy-fixture=private") =>
            {
                ("image/png", png())
            }
            "good" => return StatusCode::UNAUTHORIZED.into_response(),
            "fake" => (
                "image/png",
                b"<!doctype html><p>not a raster image</p>".to_vec(),
            ),
            "large" => {
                let mut bytes = png();
                bytes.resize(IMAGE_LIMIT + 1, 0);
                ("image/png", bytes)
            }
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn copy_image_uses_page_cookies_checks_bytes_and_refuses_a_navigated_document() {
        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let live = LiveProject::start().await;
        let requests = Arc::new(AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let site = Router::new()
            .route("/", get(|| async { fixture_page() }))
            .route(
                "/replacement",
                get(|| async { Html("<!doctype html><title>Replacement</title>") }),
            )
            .route("/image/:kind", get(fixture_image))
            .with_state(requests.clone());
        let server = tokio::spawn(
            axum::Server::from_tcp(listener)
                .unwrap()
                .serve(site.into_make_service()),
        );
        let tab = open_served_tab(&live.ensured.runtime, format!("{base}/")).await;
        let tab_id = tab.get_target_id();
        let gate = gate_of(&live.ensured.runtime, tab_id).await;
        let revision = gate.spatial_revision().unwrap();
        assert!(gate.publish_spatial(revision));
        assert_eq!(
            tokio::task::block_in_place(|| eval_string(
                &tab,
                "String(document.querySelector('#good').naturalWidth)"
            )),
            "1"
        );
        let router = &live.router;
        let runtime_id = &live.ensured.runtime_id;
        let origin = base.as_str();
        let open = |selector: &'static str| {
            let point = tokio::task::block_in_place(|| {
                eval_string(&tab, &format!("JSON.stringify((() => {{const r = document.querySelector({selector:?}).getBoundingClientRect();return [r.x+r.width/2,r.y+r.height/2]}})())"))
            });
            let [x, y]: [f64; 2] = serde_json::from_str(&point).unwrap();
            let body = json!({"runtime_id":live.ensured.runtime_id,"tab_id":tab_id,"spatial_revision":revision.to_string(),"x":x,"y":y,"modifiers":[]});
            async move {
                let (status, hit) = post(router, "context_menu", body).await;
                assert_eq!(status, StatusCode::OK, "{hit}");
                assert_eq!(
                    hit["hit"]["image"]["src"],
                    format!("{origin}/image/{}", &selector[1..])
                );
                let token = hit["menu_token"]
                    .as_str()
                    .expect("image hit must issue a menu token");
                json!({"runtime_id":runtime_id,"tab_id":tab_id,"spatial_revision":revision.to_string(),"menu_token":token})
            }
        };
        let copy = |body: Value| request(&live.router, [], Body::from(body.to_string()));
        let first = open("#good").await;
        let before_copy = requests.load(Ordering::SeqCst);
        let response = copy(first.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            to_bytes(response.into_body()).await.unwrap().as_ref(),
            png()
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            before_copy + 1,
            "the protected response was fetched in Chrome"
        );
        let replay = copy(first).await;
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        assert_eq!(json_body(replay).await["code"], "stale_frame");
        assert_eq!(requests.load(Ordering::SeqCst), before_copy + 1);

        for (selector, expected_status, expected_code) in [
            (
                "#fake",
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_image",
            ),
            ("#large", StatusCode::PAYLOAD_TOO_LARGE, "image_too_large"),
        ] {
            let response = copy(open(selector).await).await;
            assert_eq!(response.status(), expected_status);
            assert_eq!(json_body(response).await["code"], expected_code);
        }

        let old_menu = open("#good").await;
        tokio::task::block_in_place(|| {
            tab.navigate_to(&format!("{base}/replacement"))
                .unwrap()
                .wait_until_navigated()
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let fresh_revision = loop {
            if let Some(new_revision) = gate.spatial_revision().filter(|rev| *rev != revision) {
                break new_revision;
            }
            assert!(Instant::now() < deadline, "navigation was not observed");
            tokio::task::yield_now().await;
        };
        assert!(gate.publish_spatial(fresh_revision));
        let before_stale = requests.load(Ordering::SeqCst);
        let mut attempted_rebind = old_menu.clone();
        attempted_rebind["spatial_revision"] = json!(fresh_revision.to_string());
        for body in [attempted_rebind, old_menu] {
            let response = copy(body).await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(json_body(response).await["code"], "stale_frame");
        }
        assert_eq!(
            requests.load(Ordering::SeqCst),
            before_stale,
            "stale requests made no image fetch"
        );
        server.abort();
        let _ = server.await;
        live.stop().await;
    }
}
