use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::{OnceLock, RwLock};

use axum::body::{boxed, Bytes, Full};
use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
use axum::Extension;
use axum::middleware::Next;
use axum::response::IntoResponse;
use flate2::write::GzEncoder;
use flate2::Compression;
use rust_embed::{EmbeddedFile, RustEmbed};

use crate::http::GuiPublicOriginCandidates;

#[derive(RustEmbed)]
#[folder = "assets/chat/"]
#[exclude = "*.map"]
pub struct ChatGuiAsset;

pub const INDEX_PATH: &str = "index.html";
pub const ASSET_PREFIX: &str = "dist/chat/";
const CACHE_CONTROL: &str = "no-cache";
const MIN_GZIP_BYTES: usize = 1024;
/// The request header an asset's body depends on.
const VARY_ENCODING: &str = "Accept-Encoding";
const ORIGIN_CANDIDATES_PLACEHOLDER: &str =
    "/*__REFACT_ORIGIN_CANDIDATES__*/ window.__REFACT_ENGINE_ORIGIN_CANDIDATES__ || []";

struct CachedGzip {
    hash: [u8; 32],
    body: Option<Bytes>,
}

static GZIP_CACHE: OnceLock<RwLock<HashMap<String, CachedGzip>>> = OnceLock::new();

pub async fn handle_gui_index(
    candidates: Option<Extension<GuiPublicOriginCandidates>>,
) -> impl IntoResponse {
    let candidates = candidates.map(|Extension(value)| value).unwrap_or_default();
    match ChatGuiAsset::get(INDEX_PATH) {
        Some(asset) => {
            let body = inject_gui_origin_candidates(asset.data, &candidates);
            asset_response(INDEX_PATH, body, StatusCode::OK)
        }
        None => html_response(
            StatusCode::SERVICE_UNAVAILABLE,
            missing_gui_index_html().as_bytes().to_vec().into(),
        ),
    }
}

pub fn inject_gui_origin_candidates(
    body: Cow<'static, [u8]>,
    candidates: &GuiPublicOriginCandidates,
) -> Cow<'static, [u8]> {
    let Ok(html) = std::str::from_utf8(body.as_ref()) else {
        return body;
    };
    let Ok(json) = serde_json::to_string(&candidates.origins) else {
        return body;
    };
    if html.contains(ORIGIN_CANDIDATES_PLACEHOLDER) {
        Cow::Owned(
            html.replace(ORIGIN_CANDIDATES_PLACEHOLDER, &json)
                .into_bytes(),
        )
    } else {
        tracing::warn!("GUI origin candidates placeholder missing; serving index.html unchanged");
        body
    }
}

pub async fn handle_gui_asset(
    Path(path): Path<String>,
    request_headers: HeaderMap,
) -> impl IntoResponse {
    if path.is_empty() || path.split('/').any(|part| part == ".." || part.is_empty()) {
        return text_response(
            StatusCode::BAD_REQUEST,
            "invalid GUI asset path".to_string(),
        );
    }

    let embedded_path = format!("{ASSET_PREFIX}{path}");
    match ChatGuiAsset::get(&embedded_path) {
        Some(asset) => embedded_asset_response(&embedded_path, asset, &request_headers),
        None => text_response(
            StatusCode::NOT_FOUND,
            format!("GUI asset not found: {path}"),
        ),
    }
}

pub fn embedded_asset_response(
    embedded_path: &str,
    asset: EmbeddedFile,
    request_headers: &HeaderMap,
) -> Response<BoxBody> {
    let etag = asset_etag(&asset);

    if etag_matches(request_headers, &etag) {
        let mut response = Response::new(boxed(Full::from(Bytes::new())));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        apply_validation_headers(&mut response, &etag);
        return response;
    }

    let compressed = if accepts_gzip(request_headers) {
        gzip_asset(embedded_path, &asset)
    } else {
        None
    };

    let content_type = content_type_for_path(embedded_path);
    let is_gzipped = compressed.is_some();
    let body = compressed.unwrap_or_else(|| Bytes::from(asset.data.into_owned()));

    let mut response = response_with_bytes(StatusCode::OK, content_type, body);
    if is_gzipped {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    apply_validation_headers(&mut response, &etag);
    response
}

/// Test seam for routers that serve GUI assets: the response for the asset at `embedded_path`
/// whose bytes are read from `file`, exactly as an embedded asset is answered.
#[cfg(any(test, feature = "test-support"))]
pub fn file_asset_response(
    embedded_path: &str,
    file: &std::path::Path,
    request_headers: &HeaderMap,
) -> std::io::Result<Response<BoxBody>> {
    let asset = rust_embed::utils::read_file_from_fs(file)?;
    Ok(embedded_asset_response(
        embedded_path,
        asset,
        request_headers,
    ))
}

/// Marks a response whose body depends on `Accept-Encoding`.
#[derive(Clone, Copy, Debug)]
struct VariesByEncoding;

/// The validator and the request header the body depends on. The mark lets
/// [`vary_by_encoding`] keep that header in `Vary` once `CorsLayer` has rewritten it.
fn apply_validation_headers(response: &mut Response<BoxBody>, etag: &str) {
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static(VARY_ENCODING));
    response.extensions_mut().insert(VariesByEncoding);
}

/// Middleware for the layer just outside `CorsLayer`. tower-http 0.4's `CorsLayer` replaces the
/// `Vary` a handler set with its own names (`Origin` and the preflight request headers), so a
/// cache could answer with an asset in an encoding the client never accepted. This puts
/// `Accept-Encoding` back on every marked asset response, 200 and 304 alike, keeping the names
/// CORS set. Other responses pass through unchanged.
pub async fn vary_by_encoding<B>(request: Request<B>, next: Next<B>) -> Response<BoxBody> {
    let mut response = next.run(request).await;
    if response.extensions().get::<VariesByEncoding>().is_some() {
        let headers = response.headers_mut();
        let listed = headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .any(|name| name == "*" || name.eq_ignore_ascii_case(VARY_ENCODING));
        if !listed {
            headers.append(header::VARY, HeaderValue::from_static(VARY_ENCODING));
        }
    }
    response
}

fn asset_etag(asset: &EmbeddedFile) -> String {
    let mut etag = String::with_capacity(66);
    etag.push('"');
    for byte in asset.metadata.sha256_hash() {
        let _ = write!(etag, "{byte:02x}");
    }
    etag.push('"');
    etag
}

fn etag_matches(request_headers: &HeaderMap, etag: &str) -> bool {
    request_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*"
                    || candidate == etag
                    || candidate
                        .strip_prefix("W/")
                        .is_some_and(|weak| weak == etag)
            })
        })
}

fn accepts_gzip(request_headers: &HeaderMap) -> bool {
    request_headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|encoding| {
                encoding
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("gzip")
            })
        })
}

fn gzip_cache() -> &'static RwLock<HashMap<String, CachedGzip>> {
    GZIP_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn gzip_asset(embedded_path: &str, asset: &EmbeddedFile) -> Option<Bytes> {
    let data = asset.data.as_ref();
    if data.len() < MIN_GZIP_BYTES {
        return None;
    }

    let hash = asset.metadata.sha256_hash();
    if let Ok(cache) = gzip_cache().read() {
        if let Some(cached) = cache.get(embedded_path) {
            if cached.hash == hash {
                return cached.body.clone();
            }
        }
    }

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    let compressed = encoder
        .write_all(data)
        .and_then(|()| encoder.finish())
        .ok()
        .filter(|compressed| compressed.len() < data.len())
        .map(Bytes::from);

    if let Ok(mut cache) = gzip_cache().write() {
        cache.insert(
            embedded_path.to_string(),
            CachedGzip {
                hash,
                body: compressed.clone(),
            },
        );
    }
    compressed
}

pub async fn handle_favicon() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

pub(crate) fn content_type_for_path(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

pub fn asset_response(
    path: &str,
    body: Cow<'static, [u8]>,
    status: StatusCode,
) -> Response<BoxBody> {
    response_with_body(status, content_type_for_path(path), body)
}

pub fn html_response(status: StatusCode, body: Cow<'static, [u8]>) -> Response<BoxBody> {
    response_with_body(status, "text/html; charset=utf-8", body)
}

pub fn text_response(status: StatusCode, body: String) -> Response<BoxBody> {
    response_with_body(
        status,
        "text/plain; charset=utf-8",
        body.into_bytes().into(),
    )
}

pub(crate) type BoxBody = axum::body::BoxBody;

fn response_with_body(
    status: StatusCode,
    content_type: &'static str,
    body: Cow<'static, [u8]>,
) -> Response<BoxBody> {
    response_with_bytes(status, content_type, Bytes::from(body.into_owned()))
}

fn response_with_bytes(
    status: StatusCode,
    content_type: &'static str,
    body: Bytes,
) -> Response<BoxBody> {
    let mut response = Response::new(boxed(Full::from(body)));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    response
}

pub fn missing_gui_index_html() -> &'static str {
    r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>Refact GUI assets missing</title>
  </head>
  <body>
    <h1>Refact GUI assets are not bundled in this build.</h1>
    <p>Run <code>cargo build</code> from <code>refact-agent/engine</code> with Node.js and npm available, or set <code>REFACT_SKIP_GUI_BUILD=1</code> only for API-only builds.</p>
  </body>
</html>
"#
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::fmt::MakeWriter;

    fn headers_with(name: header::HeaderName, value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_str(value).unwrap());
        headers
    }

    fn largest_embedded_text_asset() -> String {
        ChatGuiAsset::iter()
            .filter(|path| {
                path == INDEX_PATH
                    || path.ends_with(".js")
                    || path.ends_with(".cjs")
                    || path.ends_with(".css")
            })
            .filter_map(|path| {
                let size = ChatGuiAsset::get(path.as_ref())?.data.len();
                (size >= MIN_GZIP_BYTES).then(|| (size, path.to_string()))
            })
            .max()
            .map(|(_, path)| path)
            .expect("an embedded text asset is required to verify asset negotiation")
    }

    #[tokio::test]
    async fn gzip_serves_new_bytes_when_an_asset_is_republished_at_the_same_path() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.js");
        let mut headers = headers_with(header::ACCEPT_ENCODING, "gzip");
        for version in ["previous", "current", "previous"] {
            let content = format!("const version = '{version}';\n").repeat(100);
            std::fs::write(&path, &content).unwrap();
            let asset = rust_embed::utils::read_file_from_fs(&path).unwrap();
            let response = embedded_asset_response("dist/test/republished.js", asset, &headers);
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
            headers.insert(
                header::IF_NONE_MATCH,
                response.headers()[header::ETAG].clone(),
            );
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            let mut decoded = String::new();
            flate2::read::GzDecoder::new(body.as_ref())
                .read_to_string(&mut decoded)
                .unwrap();
            assert_eq!(decoded, content);
        }
    }

    #[test]
    fn embedded_asset_response_negotiates_gzip_and_revalidation() {
        let path = largest_embedded_text_asset();
        let asset = ChatGuiAsset::get(&path).expect("asset exists");
        let raw_len = asset.data.len();
        let etag = asset_etag(&asset);
        assert!(raw_len >= MIN_GZIP_BYTES);

        let plain = embedded_asset_response(&path, asset, &HeaderMap::new());
        assert_eq!(plain.status(), StatusCode::OK);
        assert!(!plain.headers().contains_key(header::CONTENT_ENCODING));
        assert_eq!(plain.headers().get(header::ETAG).unwrap(), etag.as_str());
        assert_eq!(
            plain.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );

        let asset = ChatGuiAsset::get(&path).expect("asset exists");
        let gzipped =
            embedded_asset_response(&path, asset, &headers_with(header::ACCEPT_ENCODING, "gzip"));
        assert_eq!(gzipped.status(), StatusCode::OK);
        assert_eq!(
            gzipped.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );

        let compressed = ChatGuiAsset::get(&path)
            .and_then(|asset| gzip_asset(&path, &asset))
            .expect("text asset compresses");
        assert!(compressed.len() < raw_len);

        let asset = ChatGuiAsset::get(&path).expect("asset exists");
        let not_modified =
            embedded_asset_response(&path, asset, &headers_with(header::IF_NONE_MATCH, &etag));
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            not_modified.headers().get(header::ETAG).unwrap(),
            etag.as_str()
        );
        assert_ne!(etag, "\"\"");
    }

    #[derive(Clone)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    struct SharedWriterGuard(Arc<Mutex<Vec<u8>>>);

    impl<'a> MakeWriter<'a> for SharedWriter {
        type Writer = SharedWriterGuard;

        fn make_writer(&'a self) -> Self::Writer {
            SharedWriterGuard(self.0.clone())
        }
    }

    impl Write for SharedWriterGuard {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
