use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::app_state::AppState;
use crate::chat::collaboration::{published, runner};
use crate::custom_error::ScratchError;
use crate::python_tool::workspace::{artifact_path_checked, PythonWorkspace};

/// Largest artifact an in-chat preview reads (the GUI previews images up to this size).
pub const PREVIEW_MAX_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Deserialize, Default)]
pub struct ArtifactQuery {
    chat_id: String,
    path: String,
    /// Also return the bounded content, read through the same checks (`preview`).
    #[serde(default)]
    preview: bool,
    /// 1-based inclusive line range of a text preview.
    line_start: Option<usize>,
    line_end: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ArtifactResolution {
    chat_id: String,
    rel_path: String,
    path: String,
    artifacts_dir: String,
    exists: bool,
    bytes: Option<u64>,
    modified_at_ms: Option<u64>,
    /// A preserved copy linked from a published thread answer (`chat_id` is its fork).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    published: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<ArtifactPreview>,
}

/// The bounded content of an artifact, shaped like the `/v1/files/read` response so the chat's
/// readers can preview artifacts kept under `.refact`, which that route never serves members.
#[derive(Debug, Serialize)]
pub struct ArtifactPreview {
    content: String,
    language: Option<String>,
    size: u64,
    truncated: bool,
    line_start: Option<usize>,
    line_end: Option<usize>,
    mtime_ms: u64,
    /// First 16 bytes of the SHA-256, hex (as `/v1/files/read`).
    digest: String,
    binary: bool,
    image_mime: Option<String>,
    image_data: Option<String>,
}

fn validate(query: &ArtifactQuery) -> Result<(), String> {
    if query.chat_id.is_empty()
        || query.chat_id.len() > 128
        || !query
            .chat_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(
            "chat_id must contain 1–128 ASCII letters, digits, underscores or hyphens".into(),
        );
    }
    crate::chat::trajectories::validate_trajectory_id(&query.chat_id).map_err(|e| e.message)?;
    if !published::valid_rel_path(&query.path) {
        return Err("path must be a relative artifact path of at most 1024 bytes with non-empty, non-traversing segments and no drive prefix, backslashes or control characters".into());
    }
    let start = query.line_start.unwrap_or(1);
    if start == 0 || query.line_end.is_some_and(|end| end < start) {
        return Err("line_start must be at least 1 and line_end at least line_start".into());
    }
    Ok(())
}

fn refusal(refusal: published::ReadRefusal) -> ScratchError {
    use published::ReadRefusal::*;
    let (status, message) = match refusal {
        Missing => (StatusCode::NOT_FOUND, "Artifact not found".to_string()),
        TooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "Artifact is larger than the {} MiB preview limit",
                PREVIEW_MAX_BYTES / (1024 * 1024)
            ),
        ),
        Refused => (
            StatusCode::BAD_REQUEST,
            "Only plain single-link artifact files are previewed".to_string(),
        ),
        Changed => (
            StatusCode::CONFLICT,
            "Artifact changed while it was read".to_string(),
        ),
        Io => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Artifact could not be read".to_string(),
        ),
    };
    ScratchError::new(status, message)
}

fn path_refused() -> ScratchError {
    ScratchError::new(
        StatusCode::BAD_REQUEST,
        "Artifact path refused: links and paths leaving the chat's artifacts are not followed"
            .into(),
    )
}

fn browser_safe_image_mime(bytes: &[u8]) -> Option<&'static str> {
    let (format, mime) = match image::guess_format(bytes).ok()? {
        image::ImageFormat::Png => (image::ImageFormat::Png, "image/png"),
        image::ImageFormat::Jpeg => (image::ImageFormat::Jpeg, "image/jpeg"),
        image::ImageFormat::Gif => (image::ImageFormat::Gif, "image/gif"),
        image::ImageFormat::WebP => (image::ImageFormat::WebP, "image/webp"),
        _ => return None,
    };
    image::ImageReader::with_format(std::io::Cursor::new(bytes), format)
        .into_dimensions()
        .ok()
        .filter(|(width, height)| *width > 0 && *height > 0)
        .map(|_| mime)
}

fn select_lines(text: &str, start: Option<usize>, end: Option<usize>) -> String {
    if start.is_none() && end.is_none() {
        return text.to_string();
    }
    let (start, end) = (start.unwrap_or(1), end.unwrap_or(usize::MAX));
    text.split_inclusive('\n')
        .enumerate()
        .filter(|(index, _)| (start..=end).contains(&(index + 1)))
        .map(|(_, line)| line)
        .collect()
}

/// The preview of `bytes`; `expect_sha256` (full hex) must match when given.
fn build_preview(
    bytes: Vec<u8>,
    mtime_ms: u64,
    query: &ArtifactQuery,
    expect_sha256: Option<&str>,
) -> Result<ArtifactPreview, ScratchError> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(&bytes);
    if expect_sha256.is_some_and(|expected| hex::encode(hash) != expected) {
        return Err(ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "A published artifact copy is damaged".into(),
        ));
    }
    let image_mime = browser_safe_image_mime(&bytes);
    let text = image_mime
        .is_none()
        .then(|| {
            std::str::from_utf8(&bytes)
                .ok()
                .filter(|text| !text.contains('\0'))
        })
        .flatten();
    let content = text
        .map(|text| select_lines(text, query.line_start, query.line_end))
        .unwrap_or_default();
    Ok(ArtifactPreview {
        content,
        language: None,
        size: bytes.len() as u64,
        truncated: false,
        line_start: query.line_start,
        line_end: query.line_end,
        mtime_ms,
        digest: hex::encode(&hash[..16]),
        binary: text.is_none(),
        image_mime: image_mime.map(str::to_string),
        image_data: image_mime.map(|_| base64::engine::general_purpose::STANDARD.encode(&bytes)),
    })
}

/// Read a chat's own artifact for preview: the directories are checked before and after the
/// no-follow open and the path must still name the file that was read.
async fn preview_own(
    root: &Path,
    path: &Path,
    query: &ArtifactQuery,
) -> Result<ArtifactPreview, ScratchError> {
    let file = published::read_regular_file(path, PREVIEW_MAX_BYTES)
        .await
        .map_err(refusal)?;
    artifact_path_checked(root, path)
        .await
        .map_err(|_| path_refused())?;
    if !file.still_at(path).await {
        return Err(refusal(published::ReadRefusal::Changed));
    }
    let mtime_ms = file.modified_at_ms.unwrap_or(0);
    build_preview(file.bytes, mtime_ms, query, None)
}

/// A fork's artifact: only the preserved copy linked from a committed answer, never the fork's
/// scratch workspace; its content must match the recorded digest.
async fn resolve_published(
    app: &AppState,
    query: &ArtifactQuery,
) -> Result<ArtifactResolution, ScratchError> {
    let found = published::resolve(app, &query.chat_id, &query.path)
        .await
        .map_err(|e| ScratchError::new(StatusCode::SERVICE_UNAVAILABLE, e))?
        .ok_or_else(|| {
            ScratchError::new(StatusCode::NOT_FOUND, "Artifact is not available".into())
        })?;
    let preview = match (&found.file, query.preview) {
        (Some(file), true) => {
            if file.bytes > PREVIEW_MAX_BYTES {
                return Err(refusal(published::ReadRefusal::TooLarge));
            }
            let read = published::read_regular_file(&file.path, PREVIEW_MAX_BYTES)
                .await
                .map_err(refusal)?;
            Some(build_preview(
                read.bytes,
                file.captured_at_ms,
                query,
                Some(file.sha256.as_str()),
            )?)
        }
        _ => None,
    };
    let path = match &found.file {
        Some(file) => file.path.clone(),
        None => found.dir.join(&query.path),
    };
    Ok(ArtifactResolution {
        chat_id: query.chat_id.clone(),
        rel_path: query.path.clone(),
        path: path.to_string_lossy().into_owned(),
        artifacts_dir: found.dir.to_string_lossy().into_owned(),
        exists: found.file.is_some(),
        bytes: found.file.as_ref().map(|file| file.bytes),
        modified_at_ms: found.file.as_ref().map(|file| file.captured_at_ms),
        published: true,
        preview,
    })
}

pub async fn handle_v1_artifacts_resolve(
    State(app): State<AppState>,
    Query(query): Query<ArtifactQuery>,
) -> Result<Json<ArtifactResolution>, ScratchError> {
    let bad = |message| ScratchError::new(StatusCode::BAD_REQUEST, message);
    validate(&query).map_err(bad)?;
    if runner::is_fork(&query.chat_id) {
        return resolve_published(&app, &query).await.map(Json);
    }
    let workspace = PythonWorkspace::existing_for_chat(&app, &query.chat_id)
        .await
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .ok_or_else(|| {
            ScratchError::new(
                StatusCode::NOT_FOUND,
                "Chat has no resolvable artifacts location".into(),
            )
        })?;
    let root = workspace.artifacts_dir();
    let path = root.join(&query.path);
    artifact_path_checked(&root, &path)
        .await
        .map_err(|_| path_refused())?;
    let meta = match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) if meta.is_file() => Some(meta),
        Ok(_) => None,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(_) => {
            return Err(ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Artifact could not be inspected".into(),
            ))
        }
    };
    let preview = match (&meta, query.preview) {
        (Some(_), true) => Some(preview_own(&root, &path, &query).await?),
        _ => None,
    };
    Ok(Json(ArtifactResolution {
        chat_id: query.chat_id,
        rel_path: query.path,
        path: path.to_string_lossy().into_owned(),
        artifacts_dir: root.to_string_lossy().into_owned(),
        exists: meta.is_some(),
        bytes: meta.as_ref().map(|m| m.len()),
        modified_at_ms: meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64),
        published: false,
        preview,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[test]
    fn artifacts_invalid_path_classes() {
        for path in [
            "", "/a", "a/", "a//b", ".", "..", "a/../b", "a/./b", "C:foo", "a\\b", "a\0b",
            "a\u{1f}b", "a\u{7f}b",
        ] {
            assert!(
                validate(&ArtifactQuery {
                    chat_id: "chat".into(),
                    path: path.into(),
                    ..Default::default()
                })
                .is_err(),
                "{path:?}"
            );
        }
        assert!(validate(&ArtifactQuery {
            chat_id: "chat".into(),
            path: "x".repeat(1025),
            ..Default::default()
        })
        .is_err());
        for id in ["", "../chat", "a.b", "chat/child", "a b"] {
            assert!(validate(&ArtifactQuery {
                chat_id: id.into(),
                path: "file".into(),
                ..Default::default()
            })
            .is_err());
        }
        assert!(validate(&ArtifactQuery {
            chat_id: "chat".into(),
            path: "folder/report ü.html".into(),
            ..Default::default()
        })
        .is_ok());
    }

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn r11_http_artifact_resolve_rejects_warm_malformed_settings() {
        use crate::tools::tool_python::tests::{fixture, warm_malformed_workspace};
        let (dir, app, _ccx) = fixture().await;
        warm_malformed_workspace(dir.path(), &app).await;
        let error = handle_v1_artifacts_resolve(
            State(app),
            Query(ArtifactQuery {
                chat_id: "python-test".into(),
                path: "report.html".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status_code, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.message, "project coordination settings invalid");
    }

    #[tokio::test]
    async fn artifacts_resolve_existing_missing_and_unknown_without_creating() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];
        let dir = temp.path().join(".refact/trajectories");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(
            dir.join("artifact-chat.json"),
            br#"{"id":"artifact-chat","messages":[]}"#,
        )
        .await
        .unwrap();
        let app = AppState::from_gcx(gcx).await;
        let workspace = PythonWorkspace::existing_for_chat(&app, "artifact-chat")
            .await
            .unwrap()
            .unwrap();
        let root = workspace.artifacts_dir();
        assert!(!root.exists());
        let router = crate::http::routers::make_refact_http_server(app.clone());
        async fn get(router: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
            let response = router
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let value =
                serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                    .unwrap();
            (status, value)
        }
        let (status, value) = get(
            router.clone(),
            "/v1/artifacts/resolve?chat_id=artifact-chat&path=report.html",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["exists"], false);
        assert_eq!(value["bytes"], serde_json::Value::Null);
        assert!(!root.exists());
        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::write(root.join("report.html"), "hello")
            .await
            .unwrap();
        let (status, value) = get(
            router.clone(),
            "/v1/artifacts/resolve?chat_id=artifact-chat&path=report.html",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["exists"], true);
        assert_eq!(value["bytes"], 5);
        assert!(value["modified_at_ms"].is_u64());
        assert_eq!(
            value["path"],
            root.join("report.html").to_string_lossy().as_ref()
        );

        assert_eq!(
            get(
                router.clone(),
                "/v1/artifacts/resolve?chat_id=artifact-chat&path=missing"
            )
            .await
            .1["exists"],
            false
        );
        let before = std::fs::read_dir(&dir).unwrap().count();
        assert!(
            PythonWorkspace::existing_for_chat(&app, "unknown-artifact-chat")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            get(
                router.clone(),
                "/v1/artifacts/resolve?chat_id=unknown-artifact-chat&path=file"
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            before,
            "entries: {:?}",
            std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect::<Vec<_>>()
        );
        for path in [
            "%2Ffile",
            "a%2F..%2Fb",
            "a%5Cb",
            "C%3Afile",
            "a%00b",
            "a%7Fb",
            "a%2F%2Fb",
        ] {
            assert_eq!(
                get(
                    router.clone(),
                    &format!("/v1/artifacts/resolve?chat_id=artifact-chat&path={path}")
                )
                .await
                .0,
                StatusCode::BAD_REQUEST
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path(), root.join("escape")).unwrap();
            assert_eq!(
                get(
                    router.clone(),
                    "/v1/artifacts/resolve?chat_id=artifact-chat&path=escape/file"
                )
                .await
                .0,
                StatusCode::BAD_REQUEST
            );
            tokio::fs::remove_dir_all(&root).await.unwrap();
            std::os::unix::fs::symlink(temp.path(), &root).unwrap();
            assert_eq!(
                get(
                    router,
                    "/v1/artifacts/resolve?chat_id=artifact-chat&path=file"
                )
                .await
                .0,
                StatusCode::BAD_REQUEST
            );
        }
    }

    async fn fetch(router: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let response = router
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    #[test]
    fn artifacts_preview_line_ranges_are_validated() {
        let query = |line_start, line_end| ArtifactQuery {
            chat_id: "chat".into(),
            path: "a.txt".into(),
            preview: true,
            line_start,
            line_end,
        };
        assert!(validate(&query(Some(0), None)).is_err());
        assert!(validate(&query(Some(3), Some(2))).is_err());
        assert!(validate(&query(None, Some(0))).is_err());
        assert!(validate(&query(Some(2), Some(2))).is_ok());
        assert!(validate(&query(None, None)).is_ok());
    }

    #[tokio::test]
    async fn artifacts_preview_reads_bounded_plain_files_only() {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];
        let dir = temp.path().join(".refact/trajectories");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(
            dir.join("preview-chat.json"),
            br#"{"id":"preview-chat","messages":[]}"#,
        )
        .await
        .unwrap();
        let app = AppState::from_gcx(gcx).await;
        let workspace = PythonWorkspace::existing_for_chat(&app, "preview-chat")
            .await
            .unwrap()
            .unwrap();
        let root = workspace.artifacts_dir();
        tokio::fs::create_dir_all(&root).await.unwrap();
        let text = "one\ntwo\nthree\n";
        std::fs::write(root.join("report.md"), text).unwrap();
        let router = crate::http::routers::make_refact_http_server(app.clone());
        let url = |rest: &str| format!("/v1/artifacts/resolve?chat_id=preview-chat&{rest}");

        let (status, value) = fetch(router.clone(), &url("path=report.md")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(value.get("preview").is_none(), "{value}");
        assert!(value.get("published").is_none(), "{value}");

        let (status, value) = fetch(router.clone(), &url("path=report.md&preview=true")).await;
        assert_eq!(status, StatusCode::OK);
        let preview = &value["preview"];
        assert_eq!(preview["content"], text);
        assert_eq!(preview["size"], 14);
        assert_eq!(preview["binary"], false);
        assert_eq!(preview["truncated"], false);
        assert_eq!(preview["image_mime"], serde_json::Value::Null);
        let digest = Sha256::digest(text.as_bytes());
        assert_eq!(preview["digest"], hex::encode(&digest[..16]));
        assert_eq!(preview["mtime_ms"], value["modified_at_ms"]);

        let (_, value) = fetch(
            router.clone(),
            &url("path=report.md&preview=true&line_start=2&line_end=2"),
        )
        .await;
        assert_eq!(value["preview"]["content"], "two\n");
        assert_eq!(value["preview"]["line_start"], 2);

        std::fs::write(root.join("data.bin"), [0u8, 1, 2, 0]).unwrap();
        let (_, value) = fetch(router.clone(), &url("path=data.bin&preview=true")).await;
        assert_eq!(value["preview"]["binary"], true);
        assert_eq!(value["preview"]["content"], "");

        let png = base64::engine::general_purpose::STANDARD
            .decode(PIXEL_PNG)
            .unwrap();
        std::fs::write(root.join("pixel.png"), &png).unwrap();
        let (_, value) = fetch(router.clone(), &url("path=pixel.png&preview=true")).await;
        assert_eq!(value["preview"]["image_mime"], "image/png");
        assert_eq!(value["preview"]["image_data"], PIXEL_PNG);

        let (status, value) = fetch(router.clone(), &url("path=missing.txt&preview=true")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["exists"], false);
        assert!(value.get("preview").is_none());

        std::fs::File::create(root.join("big.txt"))
            .unwrap()
            .set_len(PREVIEW_MAX_BYTES + 1)
            .unwrap();
        let (status, value) = fetch(router.clone(), &url("path=big.txt")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["bytes"], PREVIEW_MAX_BYTES + 1);
        let (status, _) = fetch(router.clone(), &url("path=big.txt&preview=true")).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let (status, _) = fetch(
            router.clone(),
            &url("path=report.md&preview=true&line_start=0"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        #[cfg(unix)]
        {
            std::fs::write(temp.path().join("outside.txt"), "secret").unwrap();
            std::fs::hard_link(temp.path().join("outside.txt"), root.join("hard.txt")).unwrap();
            let (status, value) = fetch(router.clone(), &url("path=hard.txt&preview=true")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(!value.to_string().contains("secret"));
            assert!(!value.to_string().contains(&*temp.path().to_string_lossy()));
            std::os::unix::fs::symlink(temp.path().join("outside.txt"), root.join("link.txt"))
                .unwrap();
            let (status, value) = fetch(router.clone(), &url("path=link.txt&preview=true")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(!value.to_string().contains(&*temp.path().to_string_lossy()));
        }
    }

    #[tokio::test]
    async fn published_fork_artifacts_serve_only_preserved_copies_of_committed_answers() {
        use crate::chat::collaboration::published::fixture;
        use crate::chat::collaboration::types::Actor;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = dunce::canonicalize(project).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone()];
        let app = AppState::from_gcx(gcx).await;
        let alice = Actor::user("acc-alice", "alice");
        let fork = fixture::ask(&app, "chat-main", &alice, &temp.path().join("scratch"))
            .await
            .unwrap();
        std::fs::write(fork.artifacts.join("report.html"), "<p>hi</p>").unwrap();
        std::fs::write(fork.artifacts.join("scratch.txt"), "draft").unwrap();
        let id = fork.fork_chat_id.clone();
        let body = format!(
            "[r](refact://artifact/{id}/report.html) [m](refact://artifact/{id}/missing.txt)"
        );
        assert!(fork.capture(&app, &body).await.is_err(), "missing.txt");
        let router = crate::http::routers::make_refact_http_server(app.clone());
        let url =
            |path: &str| format!("/v1/artifacts/resolve?chat_id={id}&path={path}&preview=true");

        // Captured, not committed (the turn may still fail or be cancelled): nothing at all.
        assert_eq!(
            fetch(router.clone(), &url("report.html")).await.0,
            StatusCode::NOT_FOUND
        );
        fork.publish(&app, &fork.participant_id, &body)
            .await
            .unwrap();

        let (status, value) = fetch(router.clone(), &url("report.html")).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["chat_id"], id.as_str());
        assert_eq!(value["published"], true);
        assert_eq!(value["exists"], true);
        assert_eq!(value["bytes"], 9);
        assert_eq!(value["preview"]["content"], "<p>hi</p>");
        let blob = std::path::PathBuf::from(value["path"].as_str().unwrap());
        assert!(blob.starts_with(project.join(".refact/collaboration/published").join(&id)));

        // Scratch files are never served, linked or not.
        assert_eq!(
            fetch(router.clone(), &url("scratch.txt")).await.0,
            StatusCode::NOT_FOUND
        );
        let (status, value) = fetch(router.clone(), &url("missing.txt")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["exists"], false);
        assert!(value.get("preview").is_none());

        // The fork's scratch changes and expires: the answer keeps what it published.
        std::fs::write(fork.artifacts.join("report.html"), "<p>changed</p>").unwrap();
        std::fs::remove_dir_all(&fork.artifacts).unwrap();
        let (status, value) = fetch(router.clone(), &url("report.html")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["preview"]["content"], "<p>hi</p>");

        // A tampered copy is refused without naming host paths.
        std::fs::write(&blob, "<p>XX</p>").unwrap();
        let (status, value) = fetch(router.clone(), &url("report.html")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !value.to_string().contains(&*temp.path().to_string_lossy()),
            "{value}"
        );
    }
}
