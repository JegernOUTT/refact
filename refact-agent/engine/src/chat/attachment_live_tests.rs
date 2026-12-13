use super::*;
use crate::llm::{adapter::StreamParseError, LlmStreamDelta};
use crate::providers::{
    config_store::provider_config_path, google_gemini::GoogleGeminiProvider,
    identity::provider_identity_from_yaml, openai_codex::OpenAICodexProvider,
    traits::ProviderTrait,
};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use reqwest::{Client, Method, StatusCode};
use std::collections::HashSet;
use std::ops::{AsyncFn, AsyncFnOnce};
use std::path::PathBuf;

fn configured<P: ProviderTrait + Default>(instance: &str, model: &str) -> P {
    assert!(
        std::env::var("REFACT_LIVE_ATTACHMENTS").as_deref() == Ok(instance),
        "opt in with REFACT_LIVE_ATTACHMENTS={instance}"
    );
    let root = std::env::var_os("REFACT_DAEMON_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").expect("HOME required")).join(".config/refact")
        });
    let bytes =
        std::fs::read(provider_config_path(&root, instance)).expect("configured provider required");
    let yaml =
        serde_yaml::from_slice(&bytes).unwrap_or_else(|_| panic!("invalid provider configuration"));
    let mut provider = P::default();
    assert!(provider_identity_from_yaml(instance, &yaml)
        .is_ok_and(|id| id.base_provider == provider.name()));
    assert!(yaml.get("credential").is_none() && provider.provider_settings_apply(yaml).is_ok());
    assert!(provider.model_selected(model), "model must be enabled");
    provider
}

fn client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .unwrap()
}

async fn answer(
    client: &Client,
    wire: WireFormat,
    http: &HttpParts,
) -> Result<String, &'static str> {
    let response = client
        .post(&http.url)
        .headers(http.headers.clone())
        .json(&http.body)
        .send()
        .await
        .map_err(|_| "inference transport failed")?;
    println!("inference HTTP {}", response.status().as_u16());
    if !response.status().is_success() {
        return Err("inference rejected");
    }
    let mut stream = response.bytes_stream().eventsource();
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        let data = event.map_err(|_| "inference stream failed")?.data;
        let deltas = match get_adapter(wire).parse_stream_chunk(&data) {
            Ok(deltas) => deltas,
            Err(StreamParseError::Skip) => continue,
            Err(_) => return Err("inference event failed"),
        };
        for delta in deltas {
            match delta {
                LlmStreamDelta::AppendContent {
                    text: part, ..
                }
                | LlmStreamDelta::AppendResponsesText {
                    text: part,
                } => text.push_str(&part),
                LlmStreamDelta::FinalizeResponsesText {
                    text: complete,
                } if complete.starts_with(&text) => text = complete,
                LlmStreamDelta::Done => {
                    return Ok(text
                        .to_ascii_lowercase()
                        .split(|c: char| !c.is_ascii_alphabetic())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" "))
                }
                _ => {}
            }
        }
    }
    Err("missing terminal event")
}

fn gemini_hash_matches(encoded: &str, expected: &[u8]) -> Result<bool, &'static str> {
    let hash = STANDARD
        .decode(encoded)
        .map_err(|_| "bad file hash encoding")?;
    match hash.len() {
        32 => Ok(hash == expected),
        64 => Ok(hex::decode(hash).map_err(|_| "bad hex digest")? == expected),
        _ => Err("unexpected file hash length"),
    }
}

const GEMINI_FILES: &str = "https://generativelanguage.googleapis.com/v1beta/files";
type ProbeResult<T> = Result<T, &'static str>;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct FilePage {
    #[serde(default)]
    files: Vec<ListedFile>,
    next_page_token: Option<String>,
}

#[derive(serde::Deserialize)]
struct ListedFile {
    name: String,
    #[serde(rename = "sha256Hash")]
    hash: String,
}

async fn inventory(
    request: &impl AsyncFn(Method, &str) -> ProbeResult<(StatusCode, Value)>,
    digest: &[u8],
) -> ProbeResult<(HashSet<String>, Option<String>)> {
    let mut names = HashSet::new();
    let mut matched = None;
    let mut token: Option<String> = None;
    for _ in 0..10 {
        let mut url = reqwest::Url::parse(GEMINI_FILES).unwrap();
        url.query_pairs_mut()
            .append_pair("fields", "nextPageToken,files(name,sha256Hash)")
            .append_pair("pageSize", "100");
        if let Some(value) = token {
            url.query_pairs_mut().append_pair("pageToken", &value);
        }
        let (status, body) = request(Method::GET, url.as_str()).await?;
        if !status.is_success() {
            return Err("file list rejected");
        }
        let page: FilePage = serde_json::from_value(body).map_err(|_| "invalid file list")?;
        for file in page.files {
            if !names.insert(file.name.clone()) {
                return Err("duplicate file in listing");
            }
            if gemini_hash_matches(&file.hash, digest)? && matched.replace(file.name).is_some() {
                return Err("ambiguous probe digest; refusing deletion");
            }
        }
        token = page.next_page_token.filter(|t| !t.is_empty());
        if token.is_none() {
            return Ok((names, matched));
        }
    }
    Err("incomplete file list")
}

async fn check_gemini_file(
    digest: &[u8],
    request: impl AsyncFn(Method, &str) -> ProbeResult<(StatusCode, Value)>,
    upload: impl std::future::Future<Output = ProbeResult<HttpParts>>,
    infer: impl AsyncFnOnce(&HttpParts) -> ProbeResult<String>,
) -> Result<String, String> {
    use crate::chat::image_files::ImageFiles;

    let (before, existing) = inventory(&request, digest).await?;
    if existing.is_some() {
        return Err("test image already exists".into());
    }
    // Finalization can create the file before receipt validation or the local cache write fails.
    let uploaded = upload
        .await
        .inspect_err(|e| eprintln!("Gemini upload: {e}"));
    let (_, matched) = inventory(&request, digest)
        .await
        .inspect_err(|e| eprintln!("Gemini cleanup unconfirmed: {e}"))?;
    let name = matched.ok_or("upload not found; cleanup could not be confirmed")?;
    let id = name.strip_prefix("files/").ok_or("invalid file name")?;
    let uri = format!("{GEMINI_FILES}/{id}");
    if before.contains(&name) || !ImageFiles::Gemini.valid_reference(&uri) {
        return Err("unsafe or pre-existing file; refusing deletion".into());
    }
    let (status, meta) = request(Method::GET, &uri).await?;
    if !status.is_success()
        || meta["uri"] != uri
        || meta["name"] != name
        || meta["mimeType"] != "image/png"
        || !gemini_hash_matches(meta["sha256Hash"].as_str().unwrap_or_default(), digest)?
    {
        return Err("file ownership not confirmed; refusing deletion".into());
    }
    let result = match uploaded {
        Err(error) => Err(error),
        Ok(http)
            if meta["state"] == "ACTIVE"
                && http
                    .body
                    .pointer("/contents/0/parts/1/fileData/fileUri")
                    .and_then(Value::as_str)
                    == Some(uri.as_str())
                && !http.body.to_string().contains("inlineData") =>
        {
            println!("Gemini ACTIVE, listed and SHA-256 verified; using fileData only");
            infer(&http).await
        }
        Ok(_) => Err("inactive file or invalid reference-only request"),
    };
    let deleted = request(Method::DELETE, &uri)
        .await
        .map(|(status, _)| status);
    let after = request(Method::GET, &uri).await.map(|(status, _)| status);
    let cleanup_failure = |detail: &str| match &result {
        Err(error) => format!("{error}; Gemini cleanup failed: {detail}"),
        Ok(_) => format!("Gemini cleanup failed: {detail}"),
    };
    let (remaining, matched) = inventory(&request, digest).await.map_err(cleanup_failure)?;
    let listed = remaining.contains(&name) || matched.is_some();
    println!("Gemini DELETE {deleted:?}; subsequent GET {after:?}; still listed: {listed}");
    if !deleted.is_ok_and(|s| s.is_success())
        || !matches!(after, Ok(StatusCode::NOT_FOUND | StatusCode::FORBIDDEN))
        || listed
    {
        return Err(cleanup_failure(&format!(
            "DELETE {deleted:?}; subsequent GET {after:?}; still listed: {listed}"
        )));
    }
    result.map_err(str::to_owned)
}

#[tokio::test]
async fn gemini_probe_cleans_up_after_finalization_even_when_the_receipt_fails() {
    use std::cell::Cell;
    let digest = Sha256::digest(b"unique synthetic PNG");
    let old = json!({"name":"files/keep", "sha256Hash":STANDARD.encode([0; 32])});
    let uri = format!("{GEMINI_FILES}/probe");
    for (state, delete_status) in [
        ("PROCESSING", StatusCode::OK),
        ("ACTIVE", StatusCode::OK),
        ("PROCESSING", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let created = Cell::new(false);
        let delete_requested = Cell::new(false);
        let deleted = || delete_requested.get() && delete_status.is_success();
        let removed = Cell::new(false);
        let item = json!({"name":"files/probe", "uri":uri, "mimeType":"image/png", "state":state,
            "sha256Hash": STANDARD.encode(hex::encode(digest))});
        let request = async |method: Method, url: &str| {
            if url.starts_with(&format!("{GEMINI_FILES}?")) {
                assert_eq!(method, Method::GET);
                if url.contains("pageToken=more") {
                    return Ok((StatusCode::OK, json!({"files":[item]})));
                }
                let mut page = json!({"files":[old]});
                if created.get() && !deleted() {
                    page["nextPageToken"] = json!("more");
                } else if deleted() {
                    removed.set(true);
                }
                return Ok((StatusCode::OK, page));
            }
            assert_eq!(url, uri, "only the new probe file may be accessed");
            assert!(created.get());
            if method == Method::DELETE {
                assert!(!delete_requested.replace(true), "duplicate deletion");
                Ok((delete_status, Value::Null))
            } else if deleted() {
                Ok((StatusCode::FORBIDDEN, Value::Null))
            } else {
                Ok((StatusCode::OK, item.clone()))
            }
        };
        let upload = async {
            created.set(true);
            Err("post-finalization error")
        };
        let result = check_gemini_file(&digest, request, upload, async |_| {
            panic!("no usable receipt")
        })
        .await;
        let error = result.unwrap_err();
        if delete_status.is_success() {
            assert_eq!(error, "post-finalization error");
            assert!(deleted() && removed.get());
        } else {
            assert!(delete_requested.get() && !removed.get());
            assert!(error.contains("post-finalization error"), "{error}");
            assert!(error.contains("Gemini cleanup failed"), "{error}");
            assert!(error.contains("500"), "{error}");
        }
    }
}

#[tokio::test]
async fn gemini_probe_refuses_ambiguous_preexisting_and_unverified_resources() {
    use std::cell::Cell;
    let digest = [1; 32];
    let hash = STANDARD.encode(digest);
    let one = json!({"name":"files/probe", "sha256Hash":hash});
    let two = json!({"name":"files/other", "sha256Hash":hash});
    let old = json!({"name":"files/probe", "sha256Hash":STANDARD.encode([2; 32])});
    for (before, after, error) in [
        (json!([one]), json!([]), "test image already exists"),
        (
            json!([old]),
            json!([one]),
            "unsafe or pre-existing file; refusing deletion",
        ),
        (
            json!([]),
            json!([one, two]),
            "ambiguous probe digest; refusing deletion",
        ),
        (
            json!([]),
            json!([{"name":"files/../escape", "sha256Hash":hash}]),
            "unsafe or pre-existing file; refusing deletion",
        ),
        (
            json!([]),
            json!([one]),
            "file ownership not confirmed; refusing deletion",
        ),
    ] {
        let attempted = Cell::new(false);
        let request = async |method: Method, url: &str| {
            assert_eq!(method, Method::GET, "must never delete");
            let body = if url.starts_with(&format!("{GEMINI_FILES}?")) {
                json!({"files":if attempted.get() { &after } else { &before }})
            } else {
                assert_eq!(url, format!("{GEMINI_FILES}/probe"));
                json!({"uri":url,"name":"files/probe","mimeType":"image/png","sha256Hash":old["sha256Hash"]})
            };
            Ok((StatusCode::OK, body))
        };
        let result = check_gemini_file(
            &digest,
            request,
            async {
                attempted.set(true);
                Err("no receipt")
            },
            async |_| panic!("unverified file"),
        )
        .await;
        assert_eq!(result.unwrap_err(), error);
        assert_eq!(attempted.get(), error != "test image already exists");
    }
}

#[tokio::test]
#[ignore = "live Gemini Files API: upload a synthetic PNG, infer from fileData, delete and verify"]
async fn gemini_file_round_trip() {
    const MODEL: &str = "gemini-3-flash-preview";
    let provider = configured::<GoogleGeminiProvider>("google_gemini", MODEL);
    let runtime = provider.build_runtime().expect("Gemini runtime");
    assert!(
        runtime.enabled && runtime.chat_endpoint == "https://generativelanguage.googleapis.com"
    );
    assert_eq!(runtime.wire_format, WireFormat::GoogleCloudCode);
    let client = client();
    let mut f = Fixture::new().await;
    f.model.base.id = format!("google_gemini/{MODEL}");
    f.model.base.name = MODEL.into();
    f.model.base.endpoint = runtime.chat_endpoint;
    f.model.base.wire_format = runtime.wire_format;
    f.model.base.api_key = runtime.api_key;
    f.model.supports_file_upload = crate::chat::supports_image_file_upload(&f.model.base);
    let colors = [[0, 0, 255], [255, 255, 0], [0, 175, 0], [255, 0, 0]];
    let mut image = image::RgbImage::from_fn(256, 96, |x, _| image::Rgb(colors[x as usize / 64]));
    // Give this run its own digest without visibly changing the stripes.
    for (pixel, byte) in image.pixels_mut().zip(Uuid::new_v4().into_bytes()) {
        pixel[0] = byte & 0x0f;
        pixel[1] = byte >> 4;
    }
    let mut png = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let mut file = f.file("sample.png", "image/png", &png).await;
    file["upload_model"] = json!(f.model.base.id);
    let files = [file];
    let message = user("Name the four vertical stripes from left to right. Only four basic color names, separated by spaces.", &files);
    {
        let mut session = f.session.lock().await;
        let mut pin = PinnedOrdinary::capture(&session.thread);
        pin.upload_consent = attachments::UploadConsent::for_send(&message.message_id, &files);
        session.settings.get_mut().unwrap().turn_settings = Some(Arc::new(pin));
    }
    let (mut http, images) = f.wire(vec![message]).await;
    assert_eq!(http.url, format!("https://generativelanguage.googleapis.com/v1beta/models/{MODEL}:streamGenerateContent?alt=sse"));
    assert_eq!(http.body["contents"].as_array().unwrap().len(), 1);
    assert_eq!(
        http.body["contents"][0]["parts"].as_array().unwrap().len(),
        2
    );
    assert!(http.body["contents"][0]["parts"][1]["inlineData"]["data"] == STANDARD.encode(&png));
    assert!(images.len() == 1 && images[&0].may_upload && images[&0].slot == Some(0));
    assert!(http.body.get("tools").is_none() && http.body.get("systemInstruction").is_none());
    let key = http.headers["x-goog-api-key"].clone();
    let digest = Sha256::digest(&png);
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let upload = async {
        let changed = image_dispatch::project(
            &f.app,
            CHAT,
            runtime.wire_format,
            &mut http,
            0,
            0,
            &images,
            true,
            || async {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )
        .await
        .map_err(|_| "Gemini upload or file-reference projection failed")?;
        if !changed || calls.load(Ordering::Relaxed) != 2 {
            return Err("missing Gemini upload or authorization");
        }
        Ok(http)
    };
    let request = async |method: Method, url: &str| {
        let read = method == Method::GET;
        let response = client
            .request(method, url)
            .header("x-goog-api-key", key.clone())
            .send()
            .await
            .map_err(|_| "Gemini file request failed")?;
        let status = response.status();
        let body = if read && status.is_success() {
            response
                .json()
                .await
                .map_err(|_| "invalid Gemini file response")?
        } else {
            Value::Null
        };
        Ok((status, body))
    };
    let result = check_gemini_file(&digest, request, upload, async |http| {
        answer(&client, runtime.wire_format, http).await
    })
    .await;
    assert_eq!(result.unwrap(), "blue yellow green red");
    println!("Gemini recognized all four colors in order from fileData only");
}

#[tokio::test]
#[ignore = "live personal Codex: send only synthetic speech inline, requires ffmpeg with flite"]
async fn astra_inline_audio() {
    const MODEL: &str = "gpt-6.3-astra";
    const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
    let mut f = Fixture::new().await;
    let path = f._dir.path().join("sample.wav");
    let output = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "flite=text='Purple bicycle. Seven lemons.':voice=slt",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&path)
        .output()
        .expect("ffmpeg with flite required");
    assert!(output.status.success());
    let wav = std::fs::read(path).unwrap();
    assert!(wav.starts_with(b"RIFF") && wav.len() < 256_000);
    let mut provider = configured::<OpenAICodexProvider>("openai_codex_personal", MODEL);
    assert!(
        provider.oauth_tokens.has_valid_access_token(),
        "valid personal Codex session required"
    );
    provider.oauth_tokens.refresh_token.clear();
    provider.session_id = Uuid::new_v4().to_string();
    let runtime = provider.build_runtime().expect("Codex runtime");
    assert!(runtime.enabled && runtime.chat_endpoint == ENDPOINT);
    assert_eq!(runtime.wire_format, WireFormat::OpenaiResponses);
    f.model.base.id = format!("openai_codex_personal/{MODEL}");
    f.model.base.name = MODEL.into();
    f.model.base.endpoint = runtime.chat_endpoint;
    f.model.base.extra_headers = runtime.extra_headers;
    f.model.base.api_key = runtime.api_key;
    f.model.supports_audio = true;
    f.model.supports_file_upload = crate::chat::supports_image_file_upload(&f.model.base);
    assert!(!f.model.supports_file_upload);
    let file = f.file("sample.wav", "audio/wav", &wav).await;
    let (http, images) = f.wire(vec![user("Transcribe the short recording. Only the spoken words. Spell out any numbers in English.", &[file])]).await;
    assert!(images.is_empty() && http.url == ENDPOINT && http.body["store"] == false);
    assert!(http.body.get("tools").is_none() && http.body["model"] == MODEL);
    assert_eq!(http.body["input"].as_array().unwrap().len(), 1);
    let parts = http.body["input"][0]["content"].as_array().unwrap();
    assert!(
        parts.len() == 2
            && parts[1]["audio_url"] == format!("data:audio/wav;base64,{}", STANDARD.encode(&wav))
    );
    let result = answer(&client(), runtime.wire_format, &http).await.unwrap();
    assert_eq!(result, "purple bicycle seven lemons");
    println!(
        "Astra 6.3 transcribed all four words; inline synthetic WAV bytes={}",
        wav.len()
    );
}
