use chrono::DateTime;
use super::stream_core::LlmStreamError;
use refact_core::llm_types::WireFormat;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, RequestBuilder, Response, Url};
use serde::Deserialize;
use std::time::{SystemTime, UNIX_EPOCH};

const OPENAI_FILES: &str = "https://api.openai.com/v1/files";
const ANTHROPIC_FILES: &str = "https://api.anthropic.com/v1/files";
const GEMINI_ORIGIN: &str = "https://generativelanguage.googleapis.com";
const GEMINI_START: &str = "https://generativelanguage.googleapis.com/upload/v1beta/files";
const ANTHROPIC_FILES_VERSION: &str = "2026-10-21";
const TTL_SECONDS: u64 = 48 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImageFiles {
    OpenAi,
    Anthropic,
    Gemini,
}

#[derive(Debug)]
pub(super) struct UploadedImage {
    pub(super) reference: String,
    pub(super) expires_at_unix: Option<u64>,
}

pub(crate) fn supports_image_file_upload(model: &refact_core::llm_types::BaseModelRecord) -> bool {
    model.credential.is_none()
        && !model
            .extra_headers
            .contains_key(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
        && match model.wire_format {
            WireFormat::GoogleCloudCode => {
                let name = model.name.strip_prefix("models/").unwrap_or(&model.name);
                model.endpoint.trim_end_matches('/') == GEMINI_ORIGIN && is_token(name, true)
            }
            wire => ImageFiles::for_route(wire, &model.endpoint).is_some(),
        }
}

impl ImageFiles {
    pub(super) fn credential_header(self) -> &'static str {
        match self {
            Self::OpenAi => "authorization",
            Self::Anthropic => "x-api-key",
            Self::Gemini => "x-goog-api-key",
        }
    }

    pub(super) fn valid_reference(self, reference: &str) -> bool {
        match self {
            Self::OpenAi => valid_file_id(reference, "file-"),
            Self::Anthropic => valid_file_id(reference, "file_"),
            Self::Gemini => valid_gemini_file_uri(reference),
        }
    }
    pub(super) fn for_route(wire: WireFormat, final_url: &str) -> Option<Self> {
        match (wire, final_url) {
            (WireFormat::OpenaiResponses, "https://api.openai.com/v1/responses") => {
                Some(Self::OpenAi)
            }
            (WireFormat::AnthropicMessages, "https://api.anthropic.com/v1/messages") => {
                Some(Self::Anthropic)
            }
            (WireFormat::GoogleCloudCode, url) => {
                let path = url.strip_prefix(GEMINI_ORIGIN)?;
                let model_method = path
                    .strip_prefix("/v1beta/models/")
                    .or_else(|| path.strip_prefix("/v1/models/"))?;
                let model = model_method
                    .strip_suffix(":streamGenerateContent?alt=sse")
                    .or_else(|| model_method.strip_suffix(":streamGenerateContent"))?;
                is_token(model, true).then_some(Self::Gemini)
            }
            _ => None,
        }
    }

    // The caller supplies a dedicated client with redirects disabled and no default headers.
    pub(super) async fn upload<F, Fut>(
        self,
        client: &Client,
        headers: &HeaderMap,
        mime: &str,
        bytes: Vec<u8>,
        authorize: &F,
    ) -> Result<UploadedImage, LlmStreamError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<(), LlmStreamError>>,
    {
        let filename =
            image_filename(mime).ok_or_else(|| "unsupported image upload MIME type".to_owned())?;
        if bytes.is_empty() {
            return Err("empty image upload".to_owned().into());
        }
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "image upload clock is invalid".to_owned())?
            .as_secs();
        let response = match self {
            Self::OpenAi | Self::Anthropic => {
                send(
                    self.multipart_request(client, headers, mime, filename, bytes)?,
                    authorize,
                )
                .await?
            }
            Self::Gemini => {
                let start = gemini_start(client, headers, mime, filename, bytes.len())?;
                send_gemini(
                    start,
                    |session| gemini_finalize(client, session, bytes),
                    authorize,
                )
                .await?
            }
        };
        let body = response
            .json()
            .await
            .map_err(|_| "invalid image upload response".to_owned())?;
        Ok(self.parse_response(body, started)?)
    }

    fn multipart_request(
        self,
        client: &Client,
        headers: &HeaderMap,
        mime: &str,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<RequestBuilder, String> {
        let file = Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str(mime)
            .map_err(|_| "invalid image upload MIME type")?;
        let form = Form::new().part("file", file);
        let ttl = TTL_SECONDS.to_string();
        let (url, auth, form) = match self {
            Self::OpenAi => (
                OPENAI_FILES,
                AUTHORIZATION.as_str(),
                form.text("purpose", "vision")
                    .text("expires_after[anchor]", "created_at")
                    .text("expires_after[seconds]", ttl),
            ),
            Self::Anthropic => (
                ANTHROPIC_FILES,
                "x-api-key",
                form.text("expires_in_seconds", ttl),
            ),
            Self::Gemini => return Err("Gemini requires a resumable upload".to_string()),
        };
        let request = client
            .post(url)
            .header(auth, credential(headers, auth)?)
            .multipart(form);
        Ok(match self {
            Self::OpenAi => {
                scope_headers(request, headers, &["openai-organization", "openai-project"])
            }
            Self::Anthropic => scope_headers(request, headers, &["anthropic-workspace-id"])
                .header("anthropic-version", ANTHROPIC_FILES_VERSION),
            Self::Gemini => unreachable!(),
        })
    }

    fn parse_response(
        self,
        body: serde_json::Value,
        started: u64,
    ) -> Result<UploadedImage, String> {
        let (reference, reported_expiry) = match self {
            Self::OpenAi => {
                let file: OpenAiFile = decode_response(body)?;
                if !valid_file_id(&file.id, "file-") || file.status.as_deref() == Some("error") {
                    return Err("invalid OpenAI image file reference".to_string());
                }
                (file.id, file.expires_at)
            }
            Self::Anthropic => {
                let file: AnthropicFile = decode_response(body)?;
                if !valid_file_id(&file.id, "file_") {
                    return Err("invalid Anthropic image file reference".to_string());
                }
                (file.id, Some(expiry_timestamp(&file.expires_at)?))
            }
            Self::Gemini => {
                let upload: GeminiUpload = decode_response(body)?;
                let file = upload.file;
                if !valid_gemini_file_uri(&file.uri)
                    || file.state.as_deref().is_some_and(|state| state != "ACTIVE")
                {
                    return Err("invalid or inactive Gemini image file reference".to_string());
                }
                let expiry = file
                    .expiration_time
                    .as_deref()
                    .map(expiry_timestamp)
                    .transpose()?;
                (file.uri, expiry)
            }
        };
        let deadline = started.saturating_add(TTL_SECONDS);
        let expiry = reported_expiry.unwrap_or(deadline).min(deadline);
        if expiry <= started {
            return Err("uploaded image file has expired".to_string());
        }
        Ok(UploadedImage {
            reference,
            expires_at_unix: Some(expiry),
        })
    }
}

#[derive(Deserialize)]
struct OpenAiFile {
    id: String,
    expires_at: Option<u64>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct AnthropicFile {
    id: String,
    expires_at: String,
}

#[derive(Deserialize)]
struct GeminiUpload {
    file: GeminiFile,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFile {
    uri: String,
    expiration_time: Option<String>,
    state: Option<String>,
}

fn decode_response<T: serde::de::DeserializeOwned>(body: serde_json::Value) -> Result<T, String> {
    serde_json::from_value(body).map_err(|_| "invalid image upload response".to_string())
}

fn expiry_timestamp(timestamp: &str) -> Result<u64, String> {
    DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .and_then(|time| u64::try_from(time.timestamp()).ok())
        .ok_or_else(|| "invalid image file expiration".to_string())
}

fn image_filename(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/jpeg" => "image.jpg",
        "image/png" => "image.png",
        "image/webp" => "image.webp",
        "image/gif" => "image.gif",
        "image/heic" => "image.heic",
        "image/heif" => "image.heif",
        _ => return None,
    })
}

fn credential(headers: &HeaderMap, name: &str) -> Result<HeaderValue, String> {
    let mut values = headers.get_all(name).iter();
    let valid = values.next().filter(|value| {
        let Ok(value) = value.to_str() else {
            return false;
        };
        let token = if name == AUTHORIZATION.as_str() {
            let Some((scheme, token)) = value.split_once(' ') else {
                return false;
            };
            if !scheme.eq_ignore_ascii_case("bearer") {
                return false;
            }
            token
        } else {
            value
        };
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic() && b != b',')
    });
    if values.next().is_some() {
        return Err("multiple image upload credentials".to_string());
    }
    let mut value = valid
        .ok_or("missing or invalid image upload credential")?
        .clone();
    value.set_sensitive(true);
    Ok(value)
}

fn scope_headers(
    mut request: RequestBuilder,
    headers: &HeaderMap,
    names: &[&'static str],
) -> RequestBuilder {
    for &name in names {
        for value in headers.get_all(name).iter() {
            request = request.header(name, value.clone());
        }
    }
    request
}

fn gemini_start(
    client: &Client,
    headers: &HeaderMap,
    mime: &str,
    filename: &str,
    size: usize,
) -> Result<RequestBuilder, String> {
    Ok(client
        .post(GEMINI_START)
        .header("x-goog-api-key", credential(headers, "x-goog-api-key")?)
        .header("x-goog-upload-protocol", "resumable")
        .header("x-goog-upload-command", "start")
        .header("x-goog-upload-header-content-length", size)
        .header("x-goog-upload-header-content-type", mime)
        .json(&serde_json::json!({"file": {"displayName": filename}})))
}

fn gemini_session(headers: &HeaderMap) -> Result<Url, String> {
    let mut values = headers.get_all("x-goog-upload-url").iter();
    let url = values.next().and_then(|value| value.to_str().ok());
    let invalid = || "missing or invalid Gemini upload session URL".to_string();
    let raw = url.ok_or_else(invalid)?;
    if values.next().is_some()
        || !raw.starts_with(concat!(
            "https://generativelanguage.googleapis.com",
            "/upload/"
        ))
        || !raw.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
    {
        return Err(invalid());
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if url.scheme() != "https"
        || url.host_str() != Some("generativelanguage.googleapis.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "/upload/v1beta/files" | "/upload/v1/files")
        || url.query().is_none_or(str::is_empty)
    {
        return Err(invalid());
    }
    Ok(url)
}

fn gemini_finalize(client: &Client, session: Url, bytes: Vec<u8>) -> RequestBuilder {
    client
        .post(session)
        .header("x-goog-upload-command", "upload, finalize")
        .header("x-goog-upload-offset", "0")
        .header(CONTENT_LENGTH, bytes.len())
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(bytes)
}

async fn send_gemini<F, Fut>(
    start: RequestBuilder,
    finalize: impl FnOnce(Url) -> RequestBuilder,
    authorize: &F,
) -> Result<Response, LlmStreamError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), LlmStreamError>>,
{
    let response = send(start, authorize).await?;
    let session = gemini_session(response.headers())?;
    send(finalize(session), authorize).await
}

async fn send<F, Fut>(request: RequestBuilder, authorize: &F) -> Result<Response, LlmStreamError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<(), LlmStreamError>>,
{
    let (client, request) = request.build_split();
    let request = request.map_err(|_| "image upload request failed".to_owned())?;
    authorize().await?;
    let response = client
        .execute(request)
        .await
        .map_err(|_| "image upload request failed".to_string())?;
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(format!("image upload returned HTTP {}", response.status().as_u16()).into())
    }
}

fn is_token(value: &str, allow_dot: bool) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || (allow_dot && b == b'.')
        })
        && value != "."
        && value != ".."
}

fn valid_file_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|rest| is_token(rest, false))
}

fn valid_gemini_file_uri(uri: &str) -> bool {
    uri.strip_prefix(GEMINI_ORIGIN)
        .and_then(|path| {
            path.strip_prefix("/v1beta/files/")
                .or_else(|| path.strip_prefix("/v1/files/"))
        })
        .is_some_and(|id| is_token(id, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn advertises_separate_uploads_only_for_direct_image_routes() {
        let mut model = refact_core::llm_types::BaseModelRecord {
            endpoint: format!("{GEMINI_ORIGIN}/"),
            wire_format: WireFormat::GoogleCloudCode,
            name: "models/gemini-3-flash-preview".into(),
            ..Default::default()
        };
        assert!(supports_image_file_upload(&model));
        model.name = "another/route".into();
        assert!(!supports_image_file_upload(&model));
        model.name = "gemini-3-flash-preview".into();
        model.endpoint = "https://daily-cloudcode-pa.googleapis.com".into();
        assert!(!supports_image_file_upload(&model));
        model.wire_format = WireFormat::OpenaiResponses;
        model.endpoint = "https://chatgpt.com/backend-api/codex/responses".into();
        assert!(!supports_image_file_upload(&model));
        model.endpoint = "https://api.openai.com/v1/responses".into();
        assert!(supports_image_file_upload(&model));
    }

    #[test]
    fn only_official_image_file_routes_are_eligible() {
        for (wire, url, expected) in [
            (WireFormat::OpenaiResponses, "https://api.openai.com/v1/responses", Some(ImageFiles::OpenAi)),
            (WireFormat::AnthropicMessages, "https://api.anthropic.com/v1/messages", Some(ImageFiles::Anthropic)),
            (WireFormat::GoogleCloudCode, "https://generativelanguage.googleapis.com/v1beta/models/gemini-test:streamGenerateContent?alt=sse", Some(ImageFiles::Gemini)),
            (WireFormat::GoogleCloudCode, "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse", None),
            (WireFormat::OpenaiResponses, "https://chatgpt.com/backend-api/codex/responses", None),
            (WireFormat::OpenaiResponses, "https://api.openai.com.example/v1/responses", None),
            (WireFormat::OpenaiChatCompletions, "https://api.openai.com/v1/chat/completions", None),
        ] {
            assert_eq!(ImageFiles::for_route(wire, url), expected);
        }
    }

    #[test]
    fn gemini_upload_rejects_redirected_and_non_upload_session_urls() {
        for (url, expected) in [
            ("https://generativelanguage.googleapis.com/upload/v1beta/files?upload_id=test", true),
            ("https://generativelanguage.googleapis.com.evil.example/upload/v1beta/files?upload_id=test", false),
            ("https://generativelanguage.googleapis.com/upload/../v1beta/models?upload_id=test", false),
            ("https://generativelanguage.googleapis.com/upload/v1beta/files", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-goog-upload-url", HeaderValue::from_static(url));
            assert_eq!(gemini_session(&headers).is_ok(), expected);
        }
    }

    #[tokio::test]
    async fn gemini_refuses_changed_authority_between_physical_upload_requests() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let start_url = format!("http://{}/start", listener.local_addr().unwrap());
        let final_url = format!("http://{}/finalize", listener.local_addr().unwrap());
        let current = Arc::new(AtomicBool::new(true));
        let server_current = current.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(socket.read_u8().await.unwrap());
            }
            assert!(head.starts_with(b"POST /start HTTP/1.1\r\n"));
            server_current.store(false, Ordering::Release);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\nx-goog-upload-url: https://generativelanguage.googleapis.com/upload/v1beta/files?upload_id=fixture\r\n\r\n").await.unwrap();
            drop(socket);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                    .await
                    .is_err(),
                "finalize or retry connected"
            );
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let checks = AtomicUsize::new(0);
        let authorize = || async {
            checks.fetch_add(1, Ordering::Relaxed);
            if current.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(LlmStreamError::scoped_refusal(
                    super::super::generation::PREAMBLE_SCOPE_CHANGED.into(),
                ))
            }
        };
        let error = send_gemini(
            client.post(start_url),
            |session| {
                assert_eq!(session.query(), Some("upload_id=fixture"));
                client
                    .post(final_url)
                    .body("image body must not be uploaded")
            },
            &authorize,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            super::super::generation::PREAMBLE_SCOPE_CHANGED
        );
        assert!(!error.permits_automatic_retry());
        assert_eq!(checks.load(Ordering::Relaxed), 2);
        server.await.unwrap();
    }

    #[test]
    fn receipt_refuses_expired_and_invalid_references() {
        assert!(ImageFiles::OpenAi
            .parse_response(json!({"id":"file-test","expires_at":100}), 100)
            .is_err());
        assert!(ImageFiles::Gemini
            .parse_response(
                json!({"file":{"uri":"https://other.example/v1/files/img"}}),
                100
            )
            .is_err());
        assert_eq!(
            ImageFiles::OpenAi
                .parse_response(json!({"id":"file-test","expires_at":200}), 100)
                .unwrap()
                .expires_at_unix,
            Some(200)
        );
    }
}
