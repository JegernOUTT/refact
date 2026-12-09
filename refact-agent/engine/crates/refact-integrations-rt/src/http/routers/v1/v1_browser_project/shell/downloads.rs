use std::io::SeekFrom;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyper::Body;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use refact_browser::shell::downloads::{
    files, remove_retained, retained_content, retained_list, CancelPlan, Content, DownloadError,
};
use refact_browser::shell::journal::HumanActivityKind;
use refact_browser::RuntimeOwnership;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::super::{blocking_within, RENDERER_DEADLINE, UI_COMMAND_DEADLINE};
use super::uploads::{body, current, ids, tab_fence, Current};
use crate::app_state::AppState;

const FILENAME: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');
const STREAM_CHUNK: usize = 64 * 1024;
const MAX_URL: usize = 8192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListBody {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadBody {
    download_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ContentQuery {
    download_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchBody {
    runtime_id: String,
    tab_id: String,
    url: String,
}

fn shell_runtime(current: &Current) -> Option<&Arc<RuntimeOwnership>> {
    current
        .runtime
        .as_ref()
        .filter(|(_, _, ownership)| files(ownership).is_some())
        .map(|(_, _, ownership)| ownership)
}

fn not_found() -> Response {
    super::error(StatusCode::NOT_FOUND, "not_found", "no such download")
}

fn download_error(error: DownloadError) -> Response {
    match error {
        DownloadError::NotFound => not_found(),
        DownloadError::Incomplete => super::error(
            StatusCode::CONFLICT,
            "download_incomplete",
            "the download has not completed",
        ),
        DownloadError::Completed => super::error(
            StatusCode::CONFLICT,
            "download_complete",
            "the download already completed; nothing to cancel",
        ),
    }
}

async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(work).await.map_err(|_| {
        super::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            "the download store could not be read",
        )
    })
}

pub(super) async fn list(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    if let Err(response) = body::<ListBody>(bytes) {
        return response;
    }
    let current = match current(&app).await {
        Ok(current) => current,
        Err(response) => return response,
    };
    let downloads = match shell_runtime(&current) {
        Some(ownership) => files(ownership)
            .map(|files| files.list())
            .unwrap_or_default(),
        None => {
            let profile = current.scope.profile_dir(&app.gcx.cache_dir);
            match on_disk(move || retained_list(&profile)).await {
                Ok(downloads) => downloads,
                Err(response) => return response,
            }
        }
    };
    Json(json!({"downloads": downloads})).into_response()
}

pub(super) async fn content(
    State(app): State<AppState>,
    query: Result<Query<ContentQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(rejection) => {
            return super::error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request",
                rejection.body_text(),
            )
        }
    };
    if let Err(response) = ids(&[("download_id", query.download_id.as_str())]) {
        return response;
    }
    let current = match current(&app).await {
        Ok(current) => current,
        Err(response) => return response,
    };
    let found = match shell_runtime(&current) {
        Some(ownership) => files(ownership)
            .ok_or(DownloadError::NotFound)
            .and_then(|files| files.content(&query.download_id)),
        None => {
            let profile = current.scope.profile_dir(&app.gcx.cache_dir);
            let id = query.download_id.clone();
            match on_disk(move || retained_content(&profile, &id)).await {
                Ok(found) => found.ok_or(DownloadError::NotFound),
                Err(response) => return response,
            }
        }
    };
    match found {
        Ok(content) => serve(content, headers.get(header::RANGE)).await,
        Err(DownloadError::Completed) => not_found(),
        Err(error) => download_error(error),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    Whole,
    Part(u64, u64),
    Unsatisfiable,
}

/// One `bytes=` range (inclusive end); anything this server does not serve as a single part
/// gets the whole file, as RFC 9110 allows.
fn byte_range(value: &str, len: u64) -> ByteRange {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return ByteRange::Whole;
    };
    let Some((first, last)) = spec.split_once('-').filter(|_| !spec.contains(',')) else {
        return ByteRange::Whole;
    };
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        return match last.parse::<u64>() {
            Ok(0) => ByteRange::Unsatisfiable,
            Ok(_) if len == 0 => ByteRange::Unsatisfiable,
            Ok(suffix) => ByteRange::Part(len.saturating_sub(suffix), len - 1),
            Err(_) => ByteRange::Whole,
        };
    }
    let Ok(start) = first.parse::<u64>() else {
        return ByteRange::Whole;
    };
    let end = if last.is_empty() {
        u64::MAX
    } else {
        match last.parse::<u64>() {
            Ok(end) if end >= start => end,
            _ => return ByteRange::Whole,
        }
    };
    if start >= len {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Part(start, end.min(len - 1))
}

fn disposition(filename: &str) -> String {
    format!(
        "attachment; filename*=UTF-8''{}",
        utf8_percent_encode(filename, FILENAME)
    )
}

/// Always an attachment of opaque bytes: inline content would run same-origin with the GUI.
async fn serve(content: Content, range: Option<&HeaderValue>) -> Response {
    let gone = || {
        super::error(
            StatusCode::NOT_FOUND,
            "not_found",
            "the downloaded file is no longer available",
        )
    };
    let Ok(mut file) = tokio::fs::File::open(&content.path).await else {
        return gone();
    };
    let Some(len) = file
        .metadata()
        .await
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
    else {
        return gone();
    };
    let builder = axum::http::Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_DISPOSITION, disposition(&content.filename))
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_SECURITY_POLICY, "sandbox")
        .header(header::ACCEPT_RANGES, "bytes");
    let range = range
        .and_then(|value| value.to_str().ok())
        .map_or(ByteRange::Whole, |value| byte_range(value, len));
    let (builder, start, count) = match range {
        ByteRange::Whole => (builder.status(StatusCode::OK), 0, len),
        ByteRange::Part(start, end) => (
            builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}")),
            start,
            end - start + 1,
        ),
        ByteRange::Unsatisfiable => {
            return builder
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .header(header::CONTENT_LENGTH, 0)
                .body(axum::body::boxed(Body::empty()))
                .unwrap();
        }
    };
    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return gone();
    }
    let stream = async_stream::stream! {
        let mut left = count;
        let mut buffer = vec![0u8; STREAM_CHUNK];
        while left > 0 {
            let want = (left as usize).min(STREAM_CHUNK);
            match file.read(&mut buffer[..want]).await {
                Ok(0) => {
                    yield Err::<Bytes, _>(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the file shrank"));
                    break;
                }
                Ok(read) => {
                    left -= read as u64;
                    yield Ok(Bytes::copy_from_slice(&buffer[..read]));
                }
                Err(error) => {
                    yield Err(error);
                    break;
                }
            }
        }
    };
    builder
        .header(header::CONTENT_LENGTH, count)
        .body(axum::body::boxed(Body::wrap_stream(stream)))
        .unwrap()
}

/// Cancels in Chrome through the download session; needs neither the runtime nor its lock.
fn cancel_chrome(ownership: &RuntimeOwnership, guid: &str) -> Result<(), Response> {
    let files = files(ownership).ok_or_else(not_found)?;
    blocking_within(RENDERER_DEADLINE, || files.cancel_in_browser(guid)).map_err(|error| {
        super::error(
            StatusCode::BAD_GATEWAY,
            "browser_error",
            format!(
                "the browser did not cancel the download: {}",
                refact_core::string_utils::redact_sensitive(&error)
            ),
        )
    })
}

fn stop(
    ownership: &RuntimeOwnership,
    download_id: &str,
    complete_ok: bool,
) -> Result<(), Response> {
    let files = files(ownership).ok_or_else(not_found)?;
    match files.plan_cancel(download_id) {
        Ok(CancelPlan::Done) => {}
        Ok(CancelPlan::Chrome(guid)) => cancel_chrome(ownership, &guid)?,
        Err(DownloadError::Completed) if complete_ok => return Ok(()),
        Err(error) => return Err(download_error(error)),
    }
    files.mark_canceled(ownership.shell_events().map(Arc::as_ref), download_id);
    Ok(())
}

pub(super) async fn cancel(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let post: DownloadBody = match body(bytes) {
        Ok(post) => post,
        Err(response) => return response,
    };
    if let Err(response) = ids(&[("download_id", post.download_id.as_str())]) {
        return response;
    }
    let current = match current(&app).await {
        Ok(current) => current,
        Err(response) => return response,
    };
    let Some(ownership) = shell_runtime(&current) else {
        let profile = current.scope.profile_dir(&app.gcx.cache_dir);
        let id = post.download_id.clone();
        return match on_disk(move || retained_content(&profile, &id)).await {
            Ok(Some(_)) => download_error(DownloadError::Completed),
            Ok(None) => not_found(),
            Err(response) => response,
        };
    };
    match stop(ownership, &post.download_id, false) {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(response) => response,
    }
}

pub(super) async fn remove(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let post: DownloadBody = match body(bytes) {
        Ok(post) => post,
        Err(response) => return response,
    };
    if let Err(response) = ids(&[("download_id", post.download_id.as_str())]) {
        return response;
    }
    let current = match current(&app).await {
        Ok(current) => current,
        Err(response) => return response,
    };
    let Some(ownership) = shell_runtime(&current) else {
        let profile = current.scope.profile_dir(&app.gcx.cache_dir);
        let id = post.download_id.clone();
        return match on_disk(move || remove_retained(&profile, &id)).await {
            Ok(true) => Json(json!({"ok": true})).into_response(),
            Ok(false) => not_found(),
            Err(response) => response,
        };
    };
    if let Err(response) = stop(ownership, &post.download_id, true) {
        return response;
    }
    let owner = ownership.clone();
    let id = post.download_id.clone();
    let removed = on_disk(move || {
        files(&owner)
            .ok_or(DownloadError::NotFound)
            .and_then(|files| files.remove(owner.shell_events().map(Arc::as_ref), &id))
    })
    .await;
    match removed {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(error)) => download_error(error),
        Err(response) => response,
    }
}

fn fetchable(url: &str) -> bool {
    url.len() <= MAX_URL
        && url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

pub(super) async fn fetch(
    State(app): State<AppState>,
    bytes: Result<Bytes, BytesRejection>,
) -> Response {
    let post: FetchBody = match body(bytes) {
        Ok(post) => post,
        Err(response) => return response,
    };
    if let Err(response) = ids(&[
        ("runtime_id", post.runtime_id.as_str()),
        ("tab_id", post.tab_id.as_str()),
    ]) {
        return response;
    }
    if !fetchable(&post.url) {
        return super::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "only http and https links can be saved",
        );
    }
    let ownership = match tab_fence(&app, &post.runtime_id, &post.tab_id).await {
        Ok((_, ownership)) => ownership,
        Err(response) => return response,
    };
    let Some(tab) = files(&ownership).and_then(|files| files.tab(&post.tab_id)) else {
        return super::error(StatusCode::GONE, "tab_gone", "stale tab_id: no such tab");
    };
    let fetched = blocking_within(UI_COMMAND_DEADLINE, || {
        files(&ownership)
            .ok_or_else(|| "the project browser was replaced".to_owned())
            .and_then(|files| files.fetch(&ownership, tab, &post.url))
    });
    match fetched {
        Ok(download) => {
            ownership
                .shell_journal()
                .record_human(&post.tab_id, HumanActivityKind::Download);
            Json(json!({"download": download})).into_response()
        }
        Err(detail) => super::error(
            StatusCode::BAD_GATEWAY,
            "browser_error",
            format!("the browser could not load the link: {detail}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use axum::http::Method;
    use hyper::body::to_bytes;
    use serde_json::Value;

    use super::super::uploads::tests::{
        agent_batch, agent_upload, eventually, fixture_server, json_of, Harness, Live,
    };

    #[test]
    fn single_byte_ranges_are_served_and_others_get_the_whole_file() {
        assert_eq!(byte_range("bytes=2-5", 10), ByteRange::Part(2, 5));
        assert_eq!(byte_range("bytes=8-", 10), ByteRange::Part(8, 9));
        assert_eq!(byte_range("bytes=4-400", 10), ByteRange::Part(4, 9));
        assert_eq!(byte_range("bytes=-3", 10), ByteRange::Part(7, 9));
        assert_eq!(byte_range("bytes=-30", 10), ByteRange::Part(0, 9));
        assert_eq!(byte_range("bytes=10-", 10), ByteRange::Unsatisfiable);
        assert_eq!(byte_range("bytes=-0", 10), ByteRange::Unsatisfiable);
        assert_eq!(byte_range("bytes=0-", 0), ByteRange::Unsatisfiable);
        assert_eq!(byte_range("bytes=5-2", 10), ByteRange::Whole);
        assert_eq!(byte_range("bytes=0-1,3-4", 10), ByteRange::Whole);
        assert_eq!(byte_range("items=0-1", 10), ByteRange::Whole);
        assert_eq!(byte_range("bytes=x-1", 10), ByteRange::Whole);
        assert_eq!(
            disposition("résumé 1;\"x\".txt"),
            "attachment; filename*=UTF-8''r%C3%A9sum%C3%A9%201%3B%22x%22.txt"
        );
        assert!(fetchable("https://example.test/a.png"));
        assert!(!fetchable("javascript:alert(1)"));
        assert!(!fetchable("file:///etc/passwd"));
        assert!(!fetchable(&format!(
            "https://example.test/{}",
            "a".repeat(MAX_URL)
        )));
    }

    fn retain(harness: &Harness, id: &str, body: &[u8]) -> std::path::PathBuf {
        let dir = refact_browser::shell::downloads::downloads_root(&harness.profile())
            .join("old-runtime");
        std::fs::create_dir_all(&dir).unwrap();
        let content = dir.join(id);
        std::fs::write(&content, body).unwrap();
        let download = json!({
            "download_id": id, "tab_id": "old-tab", "url": "https://example.test/r",
            "origin": "https://example.test", "filename": "résumé 1.txt", "mime": "text/plain",
            "total_bytes": body.len(), "received_bytes": body.len(), "state": "completed",
            "actor": "user", "started_ms": 1,
            "finished_ms": refact_browser::shell::events::now_ms(), "error": null, "available": true,
        });
        std::fs::write(
            dir.join(format!("{id}.json")),
            json!({"download": download, "content": content}).to_string(),
        )
        .unwrap();
        content
    }

    async fn get(harness: &Harness, id: &str, range: Option<&str>) -> Response {
        let headers: Vec<(&str, &str)> = range.into_iter().map(|range| ("range", range)).collect();
        harness
            .send(
                Method::GET,
                &format!("/v1/browser/project/downloads/content?download_id={id}"),
                &headers,
                hyper::Body::empty(),
            )
            .await
    }

    async fn bytes(response: Response) -> Vec<u8> {
        to_bytes(response.into_body()).await.unwrap().to_vec()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_downloads_are_listed_served_and_removed_while_the_browser_is_stopped() {
        let harness = Harness::new().await;
        let id = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4";
        let content = retain(&harness, id, b"0123456789");
        let (status, listed) = harness
            .post("/v1/browser/project/downloads/list", json!({}))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["downloads"].as_array().unwrap().len(), 1);
        let entry = &listed["downloads"][0];
        assert_eq!(
            (
                entry["download_id"].as_str(),
                entry["tab_id"].is_null(),
                entry["available"].as_bool()
            ),
            (Some(id), true, Some(true))
        );
        let (status, body) = harness
            .post("/v1/browser/project/downloads/list", json!({"x": 1}))
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );

        let whole = get(&harness, id, None).await;
        assert_eq!(whole.status(), StatusCode::OK);
        let header = |response: &Response, name: header::HeaderName| {
            response
                .headers()
                .get(name)
                .map(|value| value.to_str().unwrap().to_owned())
        };
        assert_eq!(
            header(&whole, header::CONTENT_TYPE).as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(
            header(&whole, header::CONTENT_DISPOSITION).as_deref(),
            Some("attachment; filename*=UTF-8''r%C3%A9sum%C3%A9%201.txt")
        );
        assert_eq!(
            header(&whole, header::X_CONTENT_TYPE_OPTIONS).as_deref(),
            Some("nosniff")
        );
        assert_eq!(
            header(&whole, header::CONTENT_SECURITY_POLICY).as_deref(),
            Some("sandbox")
        );
        assert_eq!(
            header(&whole, header::ACCEPT_RANGES).as_deref(),
            Some("bytes")
        );
        assert_eq!(
            header(&whole, header::CACHE_CONTROL).as_deref(),
            Some("no-store")
        );
        assert_eq!(
            header(&whole, header::CONTENT_LENGTH).as_deref(),
            Some("10")
        );
        assert_eq!(bytes(whole).await, b"0123456789");

        let part = get(&harness, id, Some("bytes=2-5")).await;
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header(&part, header::CONTENT_RANGE).as_deref(),
            Some("bytes 2-5/10")
        );
        assert_eq!(bytes(part).await, b"2345");
        let tail = get(&harness, id, Some("bytes=-3")).await;
        assert_eq!(bytes(tail).await, b"789");
        let beyond = get(&harness, id, Some("bytes=10-")).await;
        assert_eq!(beyond.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            header(&beyond, header::CONTENT_RANGE).as_deref(),
            Some("bytes */10")
        );

        let unknown = get(&harness, "ffffffffffffffffffffffffffffffffffffffff", None).await;
        assert_eq!(json_of(unknown).await.1["code"], "not_found");
        let invalid = get(&harness, "..%2Fsecret", None).await;
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let (status, body) = harness
            .post(
                "/v1/browser/project/downloads/cancel",
                json!({"download_id": id}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("download_complete"))
        );
        assert_eq!(
            harness
                .post(
                    "/v1/browser/project/downloads/remove",
                    json!({"download_id": id})
                )
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        assert!(!content.exists() && !content.with_file_name(format!("{id}.json")).exists());
        let (_, listed) = harness
            .post("/v1/browser/project/downloads/list", json!({}))
            .await;
        assert_eq!(listed, json!({"downloads": []}));
        assert_eq!(
            get(&harness, id, None).await.status(),
            StatusCode::NOT_FOUND
        );
        let (status, body) = harness
            .post(
                "/v1/browser/project/downloads/remove",
                json!({"download_id": id}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );
        let (status, body) = harness
            .post(
                "/v1/browser/project/downloads/fetch",
                json!({"runtime_id": "runtime", "tab_id": "tab", "url": "javascript:alert(1)"}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_request"))
        );
        let (status, body) = harness
            .post(
                "/v1/browser/project/downloads/fetch",
                json!({"runtime_id": "runtime", "tab_id": "tab", "url": "https://example.test/a"}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale_runtime"))
        );
    }

    async fn download_event(
        live: &mut Live,
        what: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Value {
        live.events
            .until(what, |event| {
                event["type"] == "download_updated" && matches(&event["download"])
            })
            .await["download"]
            .clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_downloads_are_attributed_served_canceled_fetched_and_retained() {
        use crate::integrations::browser_controller::execute_request_with_project_chat;
        use crate::integrations::browser_models::parse_browser_action_request;
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab = live.open_tab(&format!("{base}/download")).await;
        let runtime = live.runtime.clone();
        let gcx = live.harness.app.gcx.clone();
        let agent_batch = |steps: Value| {
            let request = parse_browser_action_request(json!({
                "target": {"type": "id", "id": tab}, "page_context": "none", "steps": steps,
            }))
            .unwrap();
            let (runtime, gcx) = (runtime.clone(), gcx.clone());
            async move {
                execute_request_with_project_chat(
                    runtime,
                    request,
                    &refact_core::image_policy::ImagePolicy::default(),
                    gcx,
                    Some("chat-a"),
                )
                .await
            }
        };

        live.eval(&tab, "document.getElementById('user').click()", true)
            .await;
        let user = download_event(&mut live, "user download", |download| {
            download["state"] == "completed" && download["filename"] == "user report.txt"
        })
        .await;
        assert_eq!(
            (
                user["actor"].as_str(),
                user["tab_id"].as_str(),
                user["available"].as_bool()
            ),
            (Some("user"), Some(tab.as_str()), Some(true))
        );
        assert_eq!(user["origin"], base.as_str());
        let user_id = user["download_id"].as_str().unwrap().to_owned();
        assert!(user_id.len() >= 32);
        let (_, listed) = live
            .harness
            .post("/v1/browser/project/downloads/list", json!({}))
            .await;
        assert!(listed["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["download_id"] == user_id.as_str()));
        let served = get(&live.harness, &user_id, None).await;
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(bytes(served).await, b"user download body\n");
        let part = get(&live.harness, &user_id, Some("bytes=5-12")).await;
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(bytes(part).await, b"download");
        let (status, body) = live
            .harness
            .post(
                "/v1/browser/project/downloads/cancel",
                json!({"download_id": user_id}),
            )
            .await;
        assert_eq!(
            (status, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("download_complete"))
        );
        let copy = refact_browser::shell::downloads::downloads_root(&live.harness.profile())
            .join(&live.runtime_id)
            .join(&user_id);
        assert_eq!(std::fs::read(&copy).unwrap(), b"user download body\n");
        let refused = agent_upload(&live, &tab, &copy).await;
        assert!(
            refused.contains("Upload path is not allowed"),
            "the agent must not upload the user's downloads: {refused}"
        );

        let report = agent_batch(json!([{"action": "eval", "expression": "1"}]))
            .await
            .unwrap();
        assert!(report.ok, "{report:?}");
        assert!(
            report.downloads.is_empty(),
            "a user download reached the agent: {:?}",
            report.downloads
        );

        let report = agent_batch(json!([
            {"action": "click", "locator": {"by": "css", "value": "#agent"}},
            {"action": "wait_for_download", "timeout_ms": 15000},
        ]))
        .await
        .unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(report.downloads.len(), 1);
        assert_eq!(report.downloads[0].suggested_filename, "agent.txt");
        assert_eq!(
            std::fs::read(&report.downloads[0].local_path).unwrap(),
            b"agent download body\n"
        );
        let agent = download_event(&mut live, "agent download", |download| {
            download["state"] == "completed" && download["filename"] == "agent.txt"
        })
        .await;
        assert_eq!(agent["actor"], "agent");
        let served = get(&live.harness, agent["download_id"].as_str().unwrap(), None).await;
        assert_eq!(bytes(served).await, b"agent download body\n");

        live.eval(&tab, "document.getElementById('slow').click()", true)
            .await;
        let slow = download_event(&mut live, "slow download", |download| {
            download["filename"] == "slow.bin"
        })
        .await;
        let slow_id = slow["download_id"].as_str().unwrap().to_owned();
        assert_eq!(slow["state"], "in_progress");
        let in_progress = get(&live.harness, &slow_id, None).await;
        assert_eq!(json_of(in_progress).await.1["code"], "download_incomplete");
        assert_eq!(
            live.harness
                .post(
                    "/v1/browser/project/downloads/cancel",
                    json!({"download_id": slow_id})
                )
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        download_event(&mut live, "canceled download", |download| {
            download["download_id"] == slow_id.as_str() && download["state"] == "canceled"
        })
        .await;
        assert_eq!(
            live.harness
                .post(
                    "/v1/browser/project/downloads/cancel",
                    json!({"download_id": slow_id})
                )
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        assert_eq!(
            live.harness
                .post(
                    "/v1/browser/project/downloads/remove",
                    json!({"download_id": slow_id})
                )
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        live.events
            .until("download_removed", |event| {
                event["type"] == "download_removed" && event["download_id"] == slow_id.as_str()
            })
            .await;

        let (status, fetched) = live
            .harness
            .post(
                "/v1/browser/project/downloads/fetch",
                json!({"runtime_id": live.runtime_id, "tab_id": tab, "url": format!("{base}/files/cookie")}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["download"]["actor"], "user");
        let fetched_id = fetched["download"]["download_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let fetched = download_event(&mut live, "fetched download", |download| {
            download["download_id"] == fetched_id.as_str() && download["state"] == "completed"
        })
        .await;
        assert_eq!(fetched["mime"], "text/plain");
        let served = get(&live.harness, &fetched_id, None).await;
        assert_eq!(bytes(served).await, b"shell_session=cookie-value");
        let report = agent_batch(json!([{"action": "eval", "expression": "2"}]))
            .await
            .unwrap();
        assert!(report.downloads.is_empty(), "{:?}", report.downloads);

        server.abort();
        drop(agent_batch);
        drop((runtime, gcx));
        let stopped = refact_browser::shell::downloads::downloads_root(&live.harness.profile())
            .join(&live.runtime_id)
            .join(".stopped");
        let harness = live.stop().await;
        eventually(
            "runtime stop starts the retention clock of its copies",
            || stopped.is_file(),
        )
        .await;
        let (_, listed) = harness
            .post("/v1/browser/project/downloads/list", json!({}))
            .await;
        let retained: Vec<&str> = listed["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|download| download["download_id"].as_str().unwrap())
            .collect();
        assert!(
            retained.contains(&user_id.as_str()) && retained.contains(&fetched_id.as_str()),
            "{listed}"
        );
        assert_eq!(
            bytes(get(&harness, &user_id, None).await).await,
            b"user download body\n"
        );
        let restarted =
            crate::integrations::browser_runtime::project_browser::ensure_project_runtime(
                &harness.app,
                &harness.scope,
                crate::integrations::browser_runtime::BrowserLaunchOptions::headless(true),
                std::time::Instant::now() + Duration::from_secs(60),
            )
            .await
            .unwrap();
        drop(restarted);
        let (_, listed) = harness
            .post("/v1/browser/project/downloads/list", json!({}))
            .await;
        let user = listed["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|download| download["download_id"] == user_id.as_str())
            .cloned()
            .unwrap_or_else(|| panic!("the new runtime lists retained downloads: {listed}"));
        assert!(user["tab_id"].is_null() && user["available"] == true);
        assert_eq!(
            bytes(get(&harness, &user_id, None).await).await,
            b"user download body\n"
        );
        assert!(
            crate::integrations::browser_runtime::project_browser::stop_project_runtime(
                &harness.app,
                &harness.scope
            )
            .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_cancel_needs_no_runtime_lock_and_page_strings_are_capped() {
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab = live.open_tab(&format!("{base}/download")).await;

        live.eval(&tab, "document.getElementById('slow').click()", true)
            .await;
        let slow = download_event(&mut live, "slow download", |download| {
            download["filename"] == "slow.bin"
        })
        .await;
        let slow_id = slow["download_id"].as_str().unwrap().to_owned();
        let held = live.runtime.clone().lock_owned().await;
        let canceled = tokio::time::timeout(
            Duration::from_secs(10),
            live.harness.post(
                "/v1/browser/project/downloads/cancel",
                json!({"download_id": slow_id}),
            ),
        )
        .await
        .expect("cancel answers");
        drop(held);
        assert_eq!(canceled, (StatusCode::OK, json!({"ok": true})));
        download_event(&mut live, "canceled download", |download| {
            download["download_id"] == slow_id.as_str() && download["state"] == "canceled"
        })
        .await;

        live.eval(
            &tab,
            "(() => { const link = document.createElement('a'); link.href = '/files/user.txt?q=' + 'x'.repeat(9000); document.body.append(link); link.click(); })()",
            true,
        )
        .await;
        let long = download_event(&mut live, "long download", |download| {
            download["state"] == "completed"
                && download["url"]
                    .as_str()
                    .is_some_and(|url| url.contains("?q=x"))
        })
        .await;
        let (_, listed) = live
            .harness
            .post("/v1/browser/project/downloads/list", json!({}))
            .await;
        let entry = listed["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|download| download["download_id"] == long["download_id"])
            .cloned()
            .unwrap();
        assert_eq!(entry["url"].as_str().unwrap().chars().count(), 8192);

        let report = agent_batch(
            &live,
            &tab,
            json!([
                {"action": "click", "locator": {"by": "css", "value": "#popup"}},
                {"action": "wait_for_download", "timeout_ms": 15000},
            ]),
        )
        .await
        .unwrap();
        assert!(report.ok, "{report:?}");
        assert_eq!(report.downloads.len(), 1);
        assert_eq!(report.downloads[0].suggested_filename, "popup.txt");
        let popup = download_event(&mut live, "popup download", |download| {
            download["filename"] == "popup.txt" && download["state"] == "completed"
        })
        .await;
        assert_eq!(popup["actor"], "agent");
        server.abort();
        live.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    async fn real_chrome_an_unfinished_download_is_written_where_agents_cannot_read_it() {
        let mut live = Live::start().await;
        let (base, server) = fixture_server().await;
        let tab = live.open_tab(&format!("{base}/download")).await;
        let profile = live.harness.profile();
        let agent_dir = profile.join("downloads").join(&live.runtime_id);
        let incoming = profile
            .join("refact-shell")
            .join("incoming")
            .join(&live.runtime_id);
        let names = |dir: &std::path::Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        let before = names(&agent_dir);
        live.eval(&tab, "document.getElementById('slow').click()", true)
            .await;
        let slow = download_event(&mut live, "slow download", |download| {
            download["filename"] == "slow.bin"
        })
        .await;
        assert_eq!(slow["state"], "in_progress");
        eventually("Chrome writes the unfinished download privately", || {
            !names(&incoming).is_empty()
        })
        .await;
        assert_eq!(
            names(&agent_dir),
            before,
            "an unfinished download never appears in the agent's directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&incoming).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let slow_id = slow["download_id"].as_str().unwrap().to_owned();
        assert_eq!(
            live.harness
                .post(
                    "/v1/browser/project/downloads/cancel",
                    json!({"download_id": slow_id})
                )
                .await,
            (StatusCode::OK, json!({"ok": true}))
        );
        download_event(&mut live, "canceled download", |download| {
            download["download_id"] == slow_id.as_str() && download["state"] == "canceled"
        })
        .await;
        eventually("a canceled download leaves nothing behind", || {
            names(&incoming).is_empty()
        })
        .await;
        assert_eq!(names(&agent_dir), before);
        server.abort();
        live.stop().await;
    }
}
