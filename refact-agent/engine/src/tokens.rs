use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use futures::{stream, StreamExt};
use reqwest::header::AUTHORIZATION;
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;
use tokio::sync::{Notify, OwnedMutexGuard, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::caps::{default_hf_tokenizer_template, BaseModelRecord, CodeAssistantCaps};
use crate::files_correction::preprocess_path_for_normalization;
use crate::global_context::GlobalContext;
use refact_core::model_caps::is_predefined_cloud_tokenizer;

const TOKENIZER_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const TOKENIZER_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const TOKENIZER_DOWNLOAD_ATTEMPTS: usize = 3;
const TOKENIZER_RETRY_DELAY: Duration = Duration::from_millis(200);
const TOKENIZER_MAX_BYTES: usize = 32 * 1024 * 1024;
const PREWARM_CONCURRENCY: usize = 2;
const CANCELLED: &str = "tokenizer prewarm cancelled";
static TOKENIZER_PARSE_PERMITS: Semaphore = Semaphore::const_new(2);
static TOKENIZER_BACKGROUND_PARSE: Semaphore = Semaphore::const_new(1);

#[cfg(test)]
tokio::task_local! {
    static PARSE_HOLD: Arc<dyn Fn() + Send + Sync>;
    static TOKENIZER_BODY_STARTED: Arc<Notify>;
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum TokenizerSource {
    Local(PathBuf, FileVersion, Option<[u8; 32]>),
    Remote([u8; 32]),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FileVersion {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileVersion {
    fn read(metadata: &std::fs::Metadata) -> Result<Self, String> {
        if !metadata.is_file() || metadata.len() > TOKENIZER_MAX_BYTES as u64 {
            return Err("tokenizer file is not regular or exceeds size limit".into());
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata
                .modified()
                .map_err(|_| "tokenizer file version unavailable")?,
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }
}

/// Foreground and prewarm loads of one source single-flight separately: a foreground
/// load never queues behind a prewarm read or parse of the same file.
#[derive(Default)]
struct SourceFlight {
    foreground_lock: Arc<tokio::sync::Mutex<()>>,
    prewarm_lock: Arc<tokio::sync::Mutex<()>>,
    foreground: AtomicUsize,
    changed: Notify,
}

impl SourceFlight {
    async fn foreground_arrived(&self) {
        while self.foreground.load(Ordering::Acquire) == 0 {
            self.changed.notified().await;
        }
    }
}

struct TokenizerLoadLease {
    _flight: Arc<SourceFlight>,
    _lock: OwnedMutexGuard<()>,
}

struct Foreground<'a>(&'a SourceFlight);

impl<'a> Foreground<'a> {
    fn enter(flight: &'a SourceFlight) -> Self {
        flight.foreground.fetch_add(1, Ordering::AcqRel);
        flight.changed.notify_one();
        Self(flight)
    }
}

impl Drop for Foreground<'_> {
    fn drop(&mut self) {
        self.0.foreground.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
pub(crate) struct TokenizerPrewarm {
    queue: Mutex<PrewarmQueue>,
    sources: Mutex<SourceCache>,
}

#[derive(Default)]
struct SourceCache {
    parsed: HashMap<TokenizerSource, Arc<Tokenizer>>,
    flights: HashMap<TokenizerSource, Weak<SourceFlight>>,
}

#[derive(Default)]
struct PrewarmQueue {
    running: bool,
    active: Option<CancellationToken>,
    pending: Option<(Arc<CodeAssistantCaps>, u64)>,
}

async fn tokenizer_blocking<F>(
    cancel: Option<&CancellationToken>,
    work: F,
) -> Result<Tokenizer, String>
where
    F: FnOnce() -> Result<Tokenizer, String> + Send + 'static,
{
    // Prewarm parses have their own slot and never take a foreground parse permit.
    let permit = if let Some(cancel) = cancel {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CANCELLED.into()),
            permit = TOKENIZER_BACKGROUND_PARSE.acquire() => permit.unwrap(),
        }
    } else {
        TOKENIZER_PARSE_PERMITS.acquire().await.unwrap()
    };
    let cancel = cancel.cloned();
    let worker_cancel = cancel.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if worker_cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CANCELLED.into());
        }
        work()
    })
    .await
    .map_err(|_| "tokenizer loader failed".to_string())?;
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Err(CANCELLED.into());
    }
    result
}

fn parse_tokenizer(bytes: &[u8]) -> Result<Tokenizer, String> {
    if bytes.len() > TOKENIZER_MAX_BYTES {
        return Err("tokenizer exceeds size limit".to_string());
    }
    Tokenizer::from_bytes(bytes).map_err(|_| "invalid tokenizer file".to_string())
}

async fn open_tokenizer(
    path: &Path,
    expected: Option<FileVersion>,
    digest: Option<[u8; 32]>,
    lease: Option<Arc<TokenizerLoadLease>>,
    cancel: Option<&CancellationToken>,
) -> Result<Tokenizer, String> {
    let path = path.to_path_buf();
    #[cfg(test)]
    let hold = PARSE_HOLD.try_with(|hold| hold.clone()).ok();
    tokenizer_blocking(cancel, move || {
        let _lease = lease;
        #[cfg(test)]
        if let Some(hold) = hold {
            hold();
        }
        let inspect = |metadata: std::io::Result<std::fs::Metadata>| {
            FileVersion::read(
                &metadata.map_err(|_| "failed to inspect tokenizer file".to_string())?,
            )
        };
        let before = inspect(std::fs::metadata(&path))?;
        if expected
            .as_ref()
            .is_some_and(|expected| *expected != before)
        {
            return Err("tokenizer file changed before it was read".into());
        }
        let file =
            std::fs::File::open(&path).map_err(|_| "failed to open tokenizer file".to_string())?;
        if inspect(file.metadata())? != before {
            return Err("tokenizer file changed before it was read".into());
        }
        let mut bytes = Vec::new();
        (&file)
            .take((TOKENIZER_MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| "failed to read tokenizer file".to_string())?;
        if expected.is_some()
            && (inspect(file.metadata())? != before || inspect(std::fs::metadata(path))? != before)
        {
            return Err("tokenizer file changed while it was read".into());
        }
        if digest.is_some_and(|expected| expected != <[u8; 32]>::from(Sha256::digest(&bytes))) {
            return Err("tokenizer file changed while it was read".into());
        }
        parse_tokenizer(&bytes)
    })
    .await
}

async fn download_tokenizer_file(
    http_client: &reqwest::Client,
    http_path: &str,
    tokenizer_api_token: &str,
) -> Result<Vec<u8>, String> {
    let mut req = http_client
        .get(http_path)
        .timeout(TOKENIZER_REQUEST_TIMEOUT);
    if !tokenizer_api_token.is_empty() {
        req = req.header(AUTHORIZATION, format!("Bearer {tokenizer_api_token}"));
    }
    let mut res = req
        .send()
        .await
        .map_err(|_| "tokenizer request failed".to_string())?
        .error_for_status()
        .map_err(|_| "tokenizer request returned an unsuccessful status".to_string())?;
    if res
        .content_length()
        .is_some_and(|len| len > TOKENIZER_MAX_BYTES as u64)
    {
        return Err("tokenizer exceeds size limit".to_string());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|_| "failed to read tokenizer response".to_string())?
    {
        if chunk.len() > TOKENIZER_MAX_BYTES - bytes.len() {
            return Err("tokenizer exceeds size limit".to_string());
        }
        bytes.extend_from_slice(&chunk);
        #[cfg(test)]
        if !chunk.is_empty() {
            let _ = TOKENIZER_BODY_STARTED.try_with(|started| started.notify_one());
        }
    }
    Ok(bytes)
}

fn tokenizer_load_is_disabled(tokenizer: &str) -> bool {
    tokenizer.starts_with("fake") || is_predefined_cloud_tokenizer(tokenizer)
}

fn remote_tokenizer_url<'a>(tokenizer: &'a str, hf_template: &str) -> Option<Cow<'a, str>> {
    if let Some(model) = tokenizer.strip_prefix("hf://") {
        Some(hf_template.replace("$HF_MODEL", model).into())
    } else if tokenizer.starts_with("http://") || tokenizer.starts_with("https://") {
        Some(tokenizer.into())
    } else {
        None
    }
}

fn prewarm_defaults(caps: &CodeAssistantCaps) -> [&str; 6] {
    let d = &caps.defaults;
    [
        &d.chat_default_model,
        &d.chat_model_2,
        &d.chat_thinking_model,
        &d.task_planner_agent_model,
        &d.chat_buddy_model,
        &d.chat_light_model,
    ]
}

fn caps_match(current: Option<&Arc<CodeAssistantCaps>>, expected: &Arc<CodeAssistantCaps>) -> bool {
    current.is_some_and(|current| Arc::ptr_eq(current, expected))
}

/// Queue the exact published capabilities. The single worker drains the latest
/// publication after joining any already-started blocking parse from the old one.
pub(crate) fn prewarm_tokenizers(
    gcx: Arc<GlobalContext>,
    caps: Arc<CodeAssistantCaps>,
    generation: u64,
) {
    let mut queue = gcx.tokenizer_prewarm.queue.lock().unwrap();
    if gcx.shutdown_flag.load(Ordering::Acquire)
        || gcx.client_state_refresh.caps_generation() != generation
    {
        return;
    }
    queue.pending = Some((caps, generation));
    if let Some(active) = &queue.active {
        active.cancel();
    }
    if queue.running {
        return;
    }
    queue.running = true;
    drop(queue);
    tokio::spawn(async move {
        loop {
            let next = {
                let mut queue = gcx.tokenizer_prewarm.queue.lock().unwrap();
                if gcx.shutdown_flag.load(Ordering::Acquire) {
                    queue.pending = None;
                }
                let Some((caps, generation)) = queue.pending.take() else {
                    queue.active = None;
                    queue.running = false;
                    return;
                };
                let cancel = CancellationToken::new();
                queue.active = Some(cancel.clone());
                (caps, generation, cancel)
            };
            prewarm_published_tokenizers(&gcx, &next.0, next.1, &next.2).await;
        }
    });
}

pub(crate) fn start_selection_warming(gcx: &Arc<GlobalContext>) {
    let weak = Arc::downgrade(gcx);
    let sessions = gcx.chat_sessions.clone();
    let shutdown = gcx.shutdown.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = sessions.1.activity.model_selected.notified() => {},
            }
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            warm_selected_models(&gcx, &shutdown).await;
        }
    });
}

async fn warm_selected_models(gcx: &Arc<GlobalContext>, shutdown: &CancellationToken) {
    for model in gcx
        .chat_sessions
        .1
        .activity
        .take_model_selections()
        .into_iter()
        .rev()
    {
        if shutdown.is_cancelled() {
            return;
        }
        let generation = gcx.client_state_refresh.caps_generation();
        let Some(caps) = gcx.caps_state.read().await.caps.clone() else {
            continue;
        };
        let Ok(record) = crate::caps::resolve_chat_model(caps.clone(), &model) else {
            continue;
        };
        let _ = load_resolved_tokenizer(
            gcx,
            &record.base,
            &caps.hf_tokenizer_template,
            Some((&caps, generation, shutdown)),
        )
        .await;
    }
}

async fn prewarm_published_tokenizers(
    gcx: &Arc<GlobalContext>,
    caps: &Arc<CodeAssistantCaps>,
    generation: u64,
    cancel: &CancellationToken,
) {
    let publication_changed = || async {
        let mut revisions = gcx.client_state_refresh.subscribe_caps_revisions();
        loop {
            if gcx.shutdown.is_cancelled()
                || gcx.client_state_refresh.caps_generation() != generation
                || gcx
                    .caps_state
                    .try_read()
                    .is_ok_and(|state| !caps_match(state.caps.as_ref(), caps))
            {
                cancel.cancel();
                break;
            }
            tokio::select! {
                _ = gcx.shutdown.cancelled() => {},
                _ = cancel.cancelled() => break,
                result = revisions.changed() => if result.is_err() { cancel.cancel(); break; },
            }
        }
    };
    let work = async {
        let sessions: Vec<_> = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            sessions = gcx.chat_sessions.read() => sessions.values().cloned().collect(),
        };
        let session_models = stream::iter(sessions)
            .map(|session| async move {
                let session = session.lock().await;
                (!session.closed).then(|| {
                    let override_id = session
                        .active_command
                        .model_override
                        .as_deref()
                        .unwrap_or_default();
                    [session.thread.model.clone(), override_id.to_owned()]
                })
            })
            .buffer_unordered(16)
            .filter_map(std::future::ready)
            .flat_map(stream::iter);
        let mut seen = HashSet::new();
        let models = stream::select(
            stream::iter(prewarm_defaults(caps).map(str::to_owned)),
            session_models,
        )
        .filter_map(|id| {
            let model = if !id.is_empty() && seen.insert(id.clone()) {
                crate::caps::resolve_chat_model(caps.clone(), &id).ok()
            } else {
                None
            };
            std::future::ready(model)
        });
        // Stop admitting candidates on cancellation, but do not drop futures that
        // may already be awaiting a non-abortable synchronous parser.
        models
            .take_until(cancel.cancelled())
            .for_each_concurrent(PREWARM_CONCURRENCY, |model| async move {
                let _ = load_resolved_tokenizer(
                    gcx,
                    &model.base,
                    &caps.hf_tokenizer_template,
                    Some((caps, generation, cancel)),
                )
                .await;
            })
            .await;
    };
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = publication_changed() => work.await,
        _ = &mut work => {},
    }
}

#[cfg(test)]
async fn try_download_tokenizer_file_and_open(
    http_client: &reqwest::Client,
    http_path: &str,
    tokenizer_api_token: &str,
    path: &Path,
) -> Result<Tokenizer, String> {
    try_download_tokenizer_file_and_open_with_lease(
        http_client,
        http_path,
        tokenizer_api_token,
        path,
        None,
        None,
        None,
    )
    .await
}

async fn try_download_tokenizer_file_and_open_with_lease(
    http_client: &reqwest::Client,
    http_path: &str,
    tokenizer_api_token: &str,
    path: &Path,
    lease: Option<Arc<TokenizerLoadLease>>,
    cancel: Option<&CancellationToken>,
    flight: Option<&SourceFlight>,
) -> Result<Tokenizer, String> {
    match open_tokenizer(path, None, None, lease.clone(), cancel).await {
        Ok(tokenizer) => return Ok(tokenizer),
        Err(error) if error == CANCELLED => return Err(error),
        _ => {}
    }
    let deadline = tokio::time::Instant::now() + TOKENIZER_DOWNLOAD_TIMEOUT;
    let mut last_error = "failed to download tokenizer".to_string();
    for attempt in 0..TOKENIZER_DOWNLOAD_ATTEMPTS {
        let download = tokio::time::timeout_at(deadline, async {
            if attempt != 0 {
                tokio::time::sleep(TOKENIZER_RETRY_DELAY).await;
            }
            download_tokenizer_file(http_client, http_path, tokenizer_api_token).await
        });
        let result = if let Some(cancel) = cancel {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CANCELLED.into()),
                _ = async { if let Some(flight) = flight { flight.foreground_arrived().await } else { std::future::pending().await } } => return Err(CANCELLED.into()),
                result = download => result,
            }
        } else {
            download.await
        };
        let bytes = match result {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(err)) => {
                last_error = err;
                continue;
            }
            Err(_) => return Err("tokenizer download deadline exceeded".to_string()),
        };
        let path = path.to_path_buf();
        let worker_lease = lease.clone();
        let worker_cancel = cancel.cloned();
        match tokenizer_blocking(cancel, move || {
            let _lease = worker_lease;
            let tokenizer = parse_tokenizer(&bytes)?;
            if worker_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(CANCELLED.into());
            }
            let parent = path.parent().ok_or("tokenizer path has no parent")?;
            std::fs::create_dir_all(parent)
                .map_err(|_| "failed to create tokenizer cache directory")?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)
                .map_err(|_| "failed to create tokenizer staging file")?;
            temp.write_all(&bytes)
                .and_then(|_| temp.flush())
                .map_err(|_| "failed to write tokenizer staging file")?;
            if worker_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(CANCELLED.into());
            }
            temp.persist(&path)
                .map_err(|_| "failed to publish tokenizer cache file")?;
            Ok(tokenizer)
        })
        .await
        {
            Ok(tokenizer) => return Ok(tokenizer),
            Err(error) if error == CANCELLED => return Err(error),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

async fn resolve_source(
    gcx: &GlobalContext,
    model: &BaseModelRecord,
    template: &str,
) -> Result<(TokenizerSource, PathBuf, Option<String>), String> {
    let source = &model.tokenizer;
    if source.is_empty() {
        return Err(format!(
            "failed to load tokenizer: empty tokenizer for {}",
            model.id
        ));
    }
    if let Some(url) = remote_tokenizer_url(source, template) {
        let mut url = url::Url::parse(&url).map_err(|_| "invalid tokenizer URL")?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("invalid tokenizer URL scheme".into());
        }
        url.set_fragment(None);
        let url = url.to_string();
        let mut digest = Sha256::new();
        digest.update(Sha256::digest(url.as_bytes()));
        digest.update(Sha256::digest(model.tokenizer_api_key.as_bytes()));
        let key: [u8; 32] = digest.finalize().into();
        let path = gcx
            .cache_dir
            .join("tokenizers")
            .join(format!("v2-{}", hex::encode(key)))
            .join("tokenizer.json");
        Ok((TokenizerSource::Remote(key), path, Some(url)))
    } else {
        let path = if source.starts_with("file://") {
            url::Url::parse(source)
                .ok()
                .and_then(|url| url.to_file_path().ok())
                .ok_or("invalid tokenizer file URL")?
        } else {
            // Resolve the same home-relative paths as the old loader.
            PathBuf::from(preprocess_path_for_normalization(source.clone()))
        };
        let path = tokio::fs::canonicalize(path)
            .await
            .map_err(|_| "failed to resolve tokenizer file")?;
        let version = FileVersion::read(
            &tokio::fs::metadata(&path)
                .await
                .map_err(|_| "failed to inspect tokenizer file")?,
        )?;
        #[cfg(unix)]
        let digest = None;
        #[cfg(not(unix))]
        let digest = {
            use tokio::io::AsyncReadExt;
            let mut bytes = Vec::new();
            tokio::fs::File::open(&path)
                .await
                .map_err(|_| "failed to open tokenizer file")?
                .take((TOKENIZER_MAX_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| "failed to read tokenizer file")?;
            if bytes.len() > TOKENIZER_MAX_BYTES {
                return Err("tokenizer exceeds size limit".into());
            }
            Some(Sha256::digest(&bytes).into())
        };
        Ok((
            TokenizerSource::Local(path.clone(), version, digest),
            path,
            None,
        ))
    }
}

pub async fn cached_tokenizer(
    gcx: Arc<GlobalContext>,
    model: &BaseModelRecord,
) -> Result<Option<Arc<Tokenizer>>, String> {
    if tokenizer_load_is_disabled(&model.tokenizer) {
        return Ok(None);
    }
    if !model.tokenizer.starts_with("hf://") {
        return load_resolved_tokenizer(&gcx, model, "", None).await;
    }
    if let Some(scoped) = crate::chat::scoped_cached_caps(&gcx).await {
        let caps = scoped.map_err(|error| error.message)?;
        return cached_tokenizer_for_caps(gcx, model, &caps).await;
    }
    let caps = gcx.caps_state.read().await.caps.clone();
    if let Some(caps) = caps {
        cached_tokenizer_for_caps(gcx, model, &caps).await
    } else {
        load_resolved_tokenizer(&gcx, model, &default_hf_tokenizer_template(), None).await
    }
}

pub(crate) async fn cached_tokenizer_for_caps(
    gcx: Arc<GlobalContext>,
    model: &BaseModelRecord,
    caps: &CodeAssistantCaps,
) -> Result<Option<Arc<Tokenizer>>, String> {
    load_resolved_tokenizer(&gcx, model, &caps.hf_tokenizer_template, None).await
}

async fn load_resolved_tokenizer(
    gcx: &GlobalContext,
    model: &BaseModelRecord,
    template: &str,
    prewarm: Option<(&Arc<CodeAssistantCaps>, u64, &CancellationToken)>,
) -> Result<Option<Arc<Tokenizer>>, String> {
    if tokenizer_load_is_disabled(&model.tokenizer) {
        return Ok(None);
    }
    let (source, path, url) = resolve_source(gcx, model, template).await?;
    if prewarm.is_some_and(|(_, _, cancel)| cancel.is_cancelled()) {
        return Ok(None);
    }
    let cache = &gcx.tokenizer_prewarm.sources;
    let (cached, flight) = {
        let mut cache = cache.lock().unwrap();
        let cached = cache.parsed.get(&source).cloned();
        let flight = if cached.is_none() {
            cache.flights.retain(|_, flight| flight.strong_count() != 0);
            let entry = cache.flights.entry(source.clone()).or_default();
            Some(entry.upgrade().unwrap_or_else(|| {
                let flight = Arc::new(SourceFlight::default());
                *entry = Arc::downgrade(&flight);
                flight
            }))
        } else {
            None
        };
        (cached, flight)
    };
    let tokenizer = if let Some(cached) = cached {
        cached
    } else {
        let flight = flight.unwrap();
        let background = prewarm.map(|(_, _, cancel)| cancel.child_token());
        let _foreground = prewarm.is_none().then(|| Foreground::enter(&flight));
        let lease = if let Some(cancel) = &background {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                _ = flight.foreground_arrived() => return Ok(None),
                lock = flight.prewarm_lock.clone().lock_owned() => lock,
            }
        } else {
            flight.foreground_lock.clone().lock_owned().await
        };
        let cached = cache.lock().unwrap().parsed.get(&source).cloned();
        if let Some(cached) = cached {
            cached
        } else {
            let lease = Arc::new(TokenizerLoadLease {
                _flight: flight.clone(),
                _lock: lease,
            });
            let load = async {
                if let Some(url) = url {
                    try_download_tokenizer_file_and_open_with_lease(
                        &gcx.http_client,
                        &url,
                        &model.tokenizer_api_key,
                        &path,
                        Some(lease.clone()),
                        background.as_ref(),
                        Some(&flight),
                    )
                    .await
                } else {
                    let TokenizerSource::Local(_, version, digest) = &source else {
                        unreachable!()
                    };
                    open_tokenizer(
                        &path,
                        Some(version.clone()),
                        *digest,
                        Some(lease.clone()),
                        background.as_ref(),
                    )
                    .await
                }
            };
            let mut parsed = load.await?;
            let _ = parsed.with_truncation(None);
            parsed.with_padding(None);
            let parsed = Arc::new(parsed);
            // Keep the cache bounded even when caps files are repeatedly rewritten.
            // Live/assigned sources are still held by the model aliases or callers.
            let mut cache = cache.lock().unwrap();
            // Overlapping foreground and prewarm loads share whichever published first.
            let published = cache.parsed.get(&source).cloned();
            if published.is_none() && cache.parsed.len() >= 128 {
                if let Some(key) = cache
                    .parsed
                    .iter()
                    .find(|(_, tok)| Arc::strong_count(tok) == 1)
                    .map(|(key, _)| key)
                    .or_else(|| cache.parsed.keys().next())
                    .cloned()
                {
                    cache.parsed.remove(&key);
                }
            }
            if background
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Ok(None);
            }
            published.unwrap_or_else(|| {
                cache.parsed.insert(source.clone(), parsed.clone());
                parsed
            })
        }
    };
    let alias = || {
        gcx.tokenizer_state
            .write()
            .unwrap()
            .map
            .insert(model.id.clone(), Some(tokenizer.clone()));
    };
    if let Some((caps, generation, cancel)) = prewarm {
        let guard = gcx.caps_state.read().await;
        if cancel.is_cancelled()
            || gcx.shutdown_flag.load(Ordering::Acquire)
            || !caps_match(guard.caps.as_ref(), caps)
            || !gcx
                .client_state_refresh
                .with_current_caps(generation, alias)
        {
            return Ok(None);
        }
    } else {
        alias();
    }
    Ok(Some(tokenizer))
}

/// Estimate as length / 3.5, since 3 is reasonable estimate for code, and 4 for natural language
fn estimate_tokens(text: &str) -> usize {
    1 + text.len() * 2 / 7
}

pub fn count_text_tokens(tokenizer: Option<Arc<Tokenizer>>, text: &str) -> Result<usize, String> {
    match tokenizer {
        Some(tokenizer) => match tokenizer.encode_fast(text, false) {
            Ok(tokens) => Ok(tokens.len()),
            Err(e) => Err(format!("Encoding error: {e}")),
        },
        None => Ok(estimate_tokens(text)),
    }
}

pub fn count_text_tokens_with_fallback(tokenizer: Option<Arc<Tokenizer>>, text: &str) -> usize {
    count_text_tokens(tokenizer, text).unwrap_or_else(|e| {
        tracing::error!("{e}");
        estimate_tokens(text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small_tokenizer() -> Tokenizer {
        use tokenizers::models::wordlevel::WordLevel;
        use std::collections::HashMap;
        let vocab = HashMap::from([("[UNK]".to_string(), 0), ("hello".to_string(), 1)]);
        Tokenizer::new(
            WordLevel::builder()
                .vocab(vocab.into_iter().collect())
                .unk_token("[UNK]".into())
                .build()
                .unwrap(),
        )
    }

    fn add_prewarm_model(caps: &mut CodeAssistantCaps, id: &str, source: &str) {
        caps.chat_models.insert(
            id.into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: BaseModelRecord {
                    id: id.into(),
                    tokenizer: source.into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn live_model_selection_warms_the_new_model_without_caps_reload() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("selected.json");
        std::fs::write(&path, small_tokenizer().to_string(false).unwrap()).unwrap();
        let mut caps = CodeAssistantCaps::default();
        add_prewarm_model(&mut caps, "chosen", &path.to_string_lossy());
        add_prewarm_model(&mut caps, "unused", &path.to_string_lossy());
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let generation = gcx.client_state_refresh.caps_generation();
        let activity = &gcx.chat_sessions.1.activity;
        let mut session = crate::chat::types::ChatSession::new("selection-test".into());
        session.thread.model = "chosen".into();
        activity.publish(&session);
        activity.model_selected.notified().await;
        warm_selected_models(&gcx, &gcx.shutdown).await;
        let state = gcx.tokenizer_state.read().unwrap();
        assert!(state.map.get("chosen").is_some_and(Option::is_some));
        assert!(!state.map.contains_key("unused"));
        assert_eq!(gcx.client_state_refresh.caps_generation(), generation);
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn prewarm_drains_all_in_use_models_and_shares_foreground_sources() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let mut caps = CodeAssistantCaps::default();
        for index in 0..12 {
            let id = format!("active-{index}");
            let path = dir.path().join(format!("tok-{index}.json"));
            std::fs::write(&path, small_tokenizer().to_string(false).unwrap()).unwrap();
            add_prewarm_model(&mut caps, &id, &path.to_string_lossy());
            let mut session = crate::chat::types::ChatSession::new(id.clone());
            session.thread.model = id.clone();
            gcx.chat_sessions
                .write()
                .await
                .insert(id, Arc::new(tokio::sync::Mutex::new(session)));
        }
        let source = caps.chat_models["active-0"].base.tokenizer.clone();
        add_prewarm_model(&mut caps, "alias", &source);
        caps.defaults.chat_default_model = "alias".into();
        add_prewarm_model(&mut caps, "unused", &source);
        let caps = Arc::new(caps);
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            caps.clone(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let generation = gcx.client_state_refresh.caps_generation();
        prewarm_tokenizers(gcx.clone(), caps.clone(), generation);
        tokio::time::timeout(Duration::from_secs(5), async {
            while gcx.tokenizer_prewarm.queue.lock().unwrap().running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let warm = {
            let state = gcx.tokenizer_state.read().unwrap();
            assert_eq!(state.map.len(), 13);
            assert!(!state.map.contains_key("unused"));
            assert!(Arc::ptr_eq(
                state.map["active-0"].as_ref().unwrap(),
                state.map["alias"].as_ref().unwrap()
            ));
            state.map["alias"].as_ref().unwrap().clone()
        };
        let foreground = cached_tokenizer(gcx.clone(), &caps.chat_models["alias"].base)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&warm, &foreground));
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn prewarm_drains_latest_publication_and_joins_cancelled_parser() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("second.json");
        std::fs::write(&path, small_tokenizer().to_string(false).unwrap()).unwrap();
        let mut next = CodeAssistantCaps::default();
        add_prewarm_model(&mut next, "second", &path.to_string_lossy());
        next.defaults.chat_default_model = "second".into();
        let next = Arc::new(next);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let cancel = CancellationToken::new();
        let job_cancel = cancel.clone();
        let job = tokio::spawn(async move {
            tokenizer_blocking(Some(&job_cancel), move || {
                let _ = started_tx.send(());
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(small_tokenizer())
            })
            .await
        });
        started_rx.await.unwrap();
        cancel.cancel();
        assert!(
            !job.is_finished(),
            "cancellation must wait for the active parse"
        );
        let mut first = CodeAssistantCaps::default();
        add_prewarm_model(&mut first, "first", &path.to_string_lossy());
        first.defaults.chat_default_model = "first".into();
        let first = Arc::new(first);
        let generation = gcx.client_state_refresh.caps_generation();
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            first.clone(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        prewarm_tokenizers(gcx.clone(), first, generation);
        gcx.client_state_refresh.caps_changed();
        let generation = gcx.client_state_refresh.caps_generation();
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            next.clone(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        prewarm_tokenizers(gcx.clone(), next, generation);
        release_tx.send(()).unwrap();
        assert_eq!(job.await.unwrap().unwrap_err(), CANCELLED);
        tokio::time::timeout(Duration::from_secs(5), async {
            while gcx.tokenizer_prewarm.queue.lock().unwrap().running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let state = gcx.tokenizer_state.read().unwrap();
        assert!(!state.map.contains_key("first"));
        assert!(state.map.get("second").is_some_and(Option::is_some));
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn foreground_has_a_parse_slot_while_background_parser_runs() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let job = tokio::spawn(async move {
            tokenizer_blocking(Some(&CancellationToken::new()), move || {
                let _ = started_tx.send(());
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(small_tokenizer())
            })
            .await
        });
        started_rx.await.unwrap();
        let foreground = tokio::time::timeout(
            Duration::from_secs(1),
            tokenizer_blocking(None, || Ok(small_tokenizer())),
        )
        .await;
        release_tx.send(()).unwrap();
        assert!(job.await.unwrap().is_ok());
        assert!(foreground.unwrap().is_ok());
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn prewarm_parse_leaves_both_foreground_parse_slots_free() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let prewarm = tokio::spawn(async move {
            tokenizer_blocking(Some(&CancellationToken::new()), move || {
                let _ = started_tx.send(());
                release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                Ok(small_tokenizer())
            })
            .await
        });
        started_rx.await.unwrap();
        // Each foreground parse succeeds only while the other one runs at the same time.
        let arrived = Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        let parse = |arrived: Arc<(Mutex<usize>, std::sync::Condvar)>| {
            tokenizer_blocking(None, move || {
                let (count, changed) = &*arrived;
                let mut count = count.lock().unwrap();
                *count += 1;
                changed.notify_all();
                let (count, wait) = changed
                    .wait_timeout_while(count, Duration::from_secs(2), |count| *count < 2)
                    .unwrap();
                drop(count);
                if wait.timed_out() {
                    return Err("foreground parses did not overlap".into());
                }
                Ok(small_tokenizer())
            })
        };
        let (first, second) = futures::future::join(parse(arrived.clone()), parse(arrived)).await;
        release_tx.send(()).unwrap();
        assert!(prewarm.await.unwrap().is_ok());
        assert!(
            first.is_ok() && second.is_ok(),
            "a prewarm parse took a foreground parse slot"
        );
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn foreground_load_does_not_wait_for_prewarm_parse_of_the_same_source() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let json = small_tokenizer().to_string(false).unwrap();
        let path = dir.path().join("tokenizer.json");
        std::fs::write(&path, &json).unwrap();
        let local = BaseModelRecord {
            id: "held-local".into(),
            tokenizer: path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        // An unreachable URL whose cache file exists: both loaders read the cached file.
        let remote = BaseModelRecord {
            id: "held-remote".into(),
            tokenizer: "http://127.0.0.1:9/held/tokenizer.json".into(),
            ..Default::default()
        };
        let (_, cached, _) = resolve_source(&gcx, &remote, "").await.unwrap();
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, &json).unwrap();
        let mut caps = CodeAssistantCaps::default();
        add_prewarm_model(&mut caps, &local.id, &local.tokenizer);
        add_prewarm_model(&mut caps, &remote.id, &remote.tokenizer);
        let caps = Arc::new(caps);
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            caps.clone(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        let generation = gcx.client_state_refresh.caps_generation();
        for model in [local, remote] {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let release_rx = Mutex::new(release_rx);
            let hold: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let _ = entered_tx.send(());
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
            });
            let prewarm = {
                let (gcx, caps, model) = (gcx.clone(), caps.clone(), model.clone());
                tokio::spawn(PARSE_HOLD.scope(hold, async move {
                    let cancel = CancellationToken::new();
                    load_resolved_tokenizer(&gcx, &model, "", Some((&caps, generation, &cancel)))
                        .await
                }))
            };
            tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap()
                .expect("prewarm did not enter the blocking parse");
            let foreground = tokio::time::timeout(
                Duration::from_secs(2),
                cached_tokenizer(gcx.clone(), &model),
            )
            .await;
            release_tx.send(()).unwrap();
            let warmed = prewarm.await.unwrap().unwrap();
            let foreground = foreground
                .unwrap_or_else(|_| panic!("{} waited for the prewarm parse", model.id))
                .unwrap()
                .expect("foreground tokenizer absent");
            assert!(foreground.encode("hello", false).is_ok());
            let warmed = warmed.expect("prewarm aliases the published tokenizer");
            assert!(Arc::ptr_eq(&foreground, &warmed), "{}", model.id);
        }
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn local_source_replacement_does_not_reuse_same_model_or_alias() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokenizer.json");
        std::fs::write(&path, small_tokenizer().to_string(false).unwrap()).unwrap();
        let model = BaseModelRecord {
            id: "model".into(),
            tokenizer: path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let first = cached_tokenizer(gcx.clone(), &model)
            .await
            .unwrap()
            .unwrap();
        let alias = BaseModelRecord {
            id: "alias".into(),
            tokenizer: url::Url::from_file_path(&path).unwrap().into(),
            ..Default::default()
        };
        assert!(Arc::ptr_eq(
            &first,
            &cached_tokenizer(gcx.clone(), &alias)
                .await
                .unwrap()
                .unwrap()
        ));
        let mut replacement = small_tokenizer();
        replacement.add_tokens(&[tokenizers::AddedToken::from("new", false)]);
        let temp = dir.path().join("replacement.json");
        std::fs::write(&temp, replacement.to_string(false).unwrap()).unwrap();
        std::fs::rename(&temp, &path).unwrap();
        let next = cached_tokenizer(gcx, &model).await.unwrap().unwrap();
        assert!(!Arc::ptr_eq(&first, &next));
        assert!(next.token_to_id("new").is_some());
    }

    #[test]
    fn tokenizer_load_is_disabled_for_fake_and_predefined_cloud_tokenizers() {
        assert!(tokenizer_load_is_disabled("fake"));
        assert!(tokenizer_load_is_disabled("fake-gemini"));
        assert!(tokenizer_load_is_disabled("openai"));
        assert!(tokenizer_load_is_disabled("anthropic"));
        assert!(tokenizer_load_is_disabled("claude"));
    }

    #[test]
    fn tokenizer_load_remains_enabled_for_external_tokenizer_sources() {
        assert!(!tokenizer_load_is_disabled("hf://Xenova/claude-tokenizer"));
        assert!(!tokenizer_load_is_disabled(
            "https://example.com/tokenizer.json"
        ));
        assert!(!tokenizer_load_is_disabled("file:///tmp/tokenizer.json"));
        assert!(!tokenizer_load_is_disabled("/tmp/tokenizer.json"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn source_cache_separates_credentials_and_previously_colliding_urls() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut model = BaseModelRecord {
            id: "same".into(),
            tokenizer: "https://example.invalid/a-b".into(),
            ..Default::default()
        };
        let (_, first, _) = resolve_source(&gcx, &model, "").await.unwrap();
        model.tokenizer_api_key = "private".into();
        let (_, authenticated, _) = resolve_source(&gcx, &model, "").await.unwrap();
        assert_ne!(first, authenticated);
        let cache_key_path = authenticated.strip_prefix(&gcx.cache_dir).unwrap();
        assert!(!cache_key_path
            .to_string_lossy()
            .contains(&model.tokenizer_api_key));
        model.tokenizer_api_key.clear();
        model.tokenizer = "https://example.invalid/a_b".into();
        let (_, second, _) = resolve_source(&gcx, &model, "").await.unwrap();
        assert_ne!(first, second);
    }

    fn serve_responses(responses: Vec<(u16, Vec<u8>)>) -> (String, std::thread::JoinHandle<usize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let mut count = 0;
            for (status, body) in responses {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return count;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return count,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).unwrap();
                count += 1;
                let reason = if status == 200 {
                    "OK"
                } else {
                    "Internal Server Error"
                };
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
            }
            count
        });
        (format!("http://{address}/tokenizer.json"), thread)
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn tokenizer_download_retries_invalid_body_and_preserves_existing_file_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tokenizer.json");
        std::fs::write(&path, b"initially malformed").unwrap();
        let expected = small_tokenizer();
        let expected_json = expected.to_string(false).unwrap();
        let body = expected_json.as_bytes().to_vec();
        let (url, server) = serve_responses(vec![(200, b"invalid json".to_vec()), (200, body)]);
        let loaded = try_download_tokenizer_file_and_open(&reqwest::Client::new(), &url, "", &path)
            .await
            .unwrap();
        assert_eq!(
            loaded.encode("hello", false).unwrap().get_ids(),
            expected.encode("hello", false).unwrap().get_ids()
        );
        assert_eq!(server.join().unwrap(), 2);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "staging file remained"
        );
        assert_eq!(std::fs::read(&path).unwrap(), expected_json.as_bytes());

        std::fs::write(&path, b"preserve these invalid bytes").unwrap();
        let before = std::fs::read(&path).unwrap();
        let (url, server) = serve_responses(vec![(500, Vec::new()); TOKENIZER_DOWNLOAD_ATTEMPTS]);
        let error = try_download_tokenizer_file_and_open(&reqwest::Client::new(), &url, "", &path)
            .await
            .unwrap_err();
        assert!(error.contains("unsuccessful status"), "{error}");
        assert_eq!(server.join().unwrap(), TOKENIZER_DOWNLOAD_ATTEMPTS);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "staging file remained"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn stalled_download_for_one_model_does_not_block_another_model() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/tokenizer.json", listener.local_addr().unwrap());
        let (headers_tx, headers_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let body = small_tokenizer().to_string(false).unwrap().into_bytes();
        let body_len = body.len();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let _ = headers_tx.send(());
            let _ = release_rx.await;
            let _ = stream.write_all(&body).await;
        });

        let model_a = BaseModelRecord {
            id: "stalled-model-a".into(),
            tokenizer: url,
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let tokenizer_path = dir.path().join("tokenizer.json");
        std::fs::write(&tokenizer_path, small_tokenizer().to_string(false).unwrap()).unwrap();
        let model_b = BaseModelRecord {
            id: "local-model-b".into(),
            tokenizer: tokenizer_path.to_string_lossy().into_owned(),
            ..Default::default()
        };

        let download_gcx = gcx.clone();
        let download = tokio::spawn(async move { cached_tokenizer(download_gcx, &model_a).await });
        tokio::time::timeout(Duration::from_secs(2), headers_rx)
            .await
            .expect("server did not send response headers")
            .expect("header notification dropped");

        let local_gcx = gcx;
        let mut local = tokio::spawn(async move { cached_tokenizer(local_gcx, &model_b).await });
        let local_result = tokio::time::timeout(Duration::from_secs(2), &mut local).await;
        let local_completed_before_release = local_result.is_ok();

        let _ = release_tx.send(());
        server.await.expect("server task failed");
        let download_result = tokio::time::timeout(Duration::from_secs(2), download)
            .await
            .expect("download task did not finish after body release")
            .expect("download task panicked");
        let local_result = match local_result {
            Ok(joined) => joined,
            Err(_) => tokio::time::timeout(Duration::from_secs(2), &mut local)
                .await
                .expect("local tokenizer task did not finish after cleanup"),
        };

        let loaded = local_result
            .expect("local tokenizer task panicked")
            .expect("local tokenizer failed")
            .expect("local tokenizer unexpectedly absent");
        assert!(
            download_result.is_ok(),
            "valid tokenizer body failed to load"
        );
        assert!(loaded.encode("hello", false).is_ok());
        assert!(
            local_completed_before_release,
            "local tokenizer load was blocked by another model's stalled download"
        );
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn concurrent_loads_of_same_model_share_one_download_and_arc() {
        assert_concurrent_loads_share_one_download(true).await;
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn different_models_sharing_a_cache_path_download_once() {
        assert_concurrent_loads_share_one_download(false).await;
    }

    async fn assert_concurrent_loads_share_one_download(same_model: bool) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let gcx = crate::global_context::tests::make_test_gcx().await;
        let body = small_tokenizer().to_string(false).unwrap().into_bytes();
        let body_len = body.len();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/tokenizer.json", listener.local_addr().unwrap());
        let (headers_tx, headers_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let _ = headers_tx.send(());
            let mut release_rx = release_rx;
            let mut duplicate = tokio::select! {
                _ = &mut release_rx => None,
                result = listener.accept() => {
                    let duplicate = result.unwrap().0;
                    let _ = release_rx.await;
                    Some(duplicate)
                }
            };
            let _ = stream.write_all(&body).await;
            if duplicate.is_none() {
                duplicate = tokio::time::timeout(Duration::from_millis(200), listener.accept())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|(stream, _)| stream);
            }
            if let Some(mut duplicate) = duplicate {
                let _ = tokio::time::timeout(Duration::from_secs(2), duplicate.read(&mut request))
                    .await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
                );
                let _ = duplicate.write_all(response.as_bytes()).await;
                let _ = duplicate.write_all(&body).await;
                true
            } else {
                false
            }
        });

        let model = BaseModelRecord {
            id: "same-model".into(),
            tokenizer: url,
            ..Default::default()
        };
        let first_gcx = gcx.clone();
        let first_model = model.clone();
        let mut first =
            tokio::spawn(async move { cached_tokenizer(first_gcx, &first_model).await });
        tokio::time::timeout(Duration::from_secs(2), headers_rx)
            .await
            .expect("server did not receive the first request")
            .expect("header notification dropped");
        let mut second_model = model.clone();
        if !same_model {
            second_model.id = "another-model".into();
        }
        let mut second = Box::pin(cached_tokenizer(gcx, &second_model));
        let second_pending = futures::poll!(second.as_mut()).is_pending();
        let before_release = tokio::time::timeout(Duration::from_millis(200), &mut second).await;
        let waited_for_release = before_release.is_err();
        let _ = release_tx.send(());
        let extra_request = server.await.expect("server task failed");
        let first_result = tokio::time::timeout(Duration::from_secs(2), &mut first)
            .await
            .expect("first caller timed out")
            .expect("first caller panicked");
        let second_result = match before_release {
            Ok(result) => result,
            Err(_) => tokio::time::timeout(Duration::from_secs(2), &mut second)
                .await
                .expect("second caller timed out"),
        }
        .expect("second load failed");

        let first = first_result
            .expect("first load failed")
            .expect("first tokenizer absent");
        let second = second_result.expect("second tokenizer absent");
        assert!(
            second_pending,
            "second caller did not wait for the gated load"
        );
        assert!(
            waited_for_release,
            "second load completed before the gated response was released"
        );
        assert!(
            !extra_request,
            "more than one HTTP request was received for the same model"
        );
        assert!(
            Arc::ptr_eq(&first, &second),
            "verified source did not share a parsed tokenizer"
        );
        assert_eq!(
            first.encode("hello", false).unwrap().get_ids(),
            second.encode("hello", false).unwrap().get_ids()
        );
    }

    #[tokio::test]
    async fn tokenizer_request_timeout_covers_stalled_response_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{timeout, timeout_at, Instant};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/tokenizer.json", listener.local_addr().unwrap());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let body_started = Arc::new(Notify::new());
        let download = TOKENIZER_BODY_STARTED.scope(
            body_started.clone(),
            download_tokenizer_file(&client, &url, ""),
        );
        tokio::pin!(download);
        let stall_body = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                assert!(headers.len() < 16 * 1024);
                headers.push(stream.read_u8().await.unwrap());
            }
            assert!(headers.starts_with(b"GET /tokenizer.json HTTP/1.1\r\n"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx")
                .await
                .unwrap();
            body_started.notified().await;
            stream
        };
        let started = Instant::now();
        assert!(futures::poll!(download.as_mut()).is_pending());
        let latest_deadline = Instant::now() + TOKENIZER_REQUEST_TIMEOUT;
        let _peer = tokio::select! {
            result = &mut download => panic!("download ended before the body stalled: {result:?}"),
            peer = timeout(Duration::from_secs(5), stall_body) => {
                peer.expect("tokenizer client did not consume the partial response")
            }
        };

        tokio::time::pause();
        let error = timeout_at(latest_deadline + Duration::from_secs(1), download)
            .await
            .expect("stalled body outlived the request timeout")
            .unwrap_err();
        assert!(started.elapsed() >= TOKENIZER_REQUEST_TIMEOUT);
        assert_eq!(error, "failed to read tokenizer response");
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn cancelled_tokenizer_blocking_keeps_permit_until_worker_exits() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let waiter = tokio::spawn(async move {
            tokenizer_blocking(None, move || {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                finished_tx.send(()).unwrap();
                Ok(small_tokenizer())
            })
            .await
        });
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || started_rx.recv().unwrap()),
        )
        .await
        .expect("worker did not start")
        .unwrap();
        waiter.abort();
        let permit_retained = TOKENIZER_PARSE_PERMITS.try_acquire_many(2).is_err();
        release_tx.send(()).unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || finished_rx.recv().unwrap()),
        )
        .await
        .expect("worker did not finish")
        .unwrap();
        drop(
            tokio::time::timeout(
                Duration::from_secs(2),
                TOKENIZER_PARSE_PERMITS.acquire_many(2),
            )
            .await
            .expect("worker did not release parse permit")
            .unwrap(),
        );
        assert!(
            permit_retained,
            "cancelling the waiter released the worker's permit"
        );
    }

    #[tokio::test]
    #[serial_test::serial(tokenizer_blocking)]
    async fn cancelled_tokenizer_worker_keeps_model_lease_until_worker_exits() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let model_id = "cancelled-open/model";
        let state = crate::global_context::tests::make_test_gcx()
            .await
            .tokenizer_state
            .clone();
        let lock = state.read().unwrap().download_lock(model_id);
        let lease = Arc::new(lock.clone().lock_owned().await);
        let worker_lease = lease;
        let waiter = tokio::spawn(async move {
            tokenizer_blocking(None, move || {
                let _lease = worker_lease;
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                finished_tx.send(()).unwrap();
                Ok(small_tokenizer())
            })
            .await
        });
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || started_rx.recv().unwrap()),
        )
        .await
        .expect("blocking worker did not start")
        .unwrap();
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        let same_lock = state.read().unwrap().download_lock(model_id);
        assert!(Arc::ptr_eq(&lock, &same_lock));
        assert!(
            lock.try_lock().is_err(),
            "worker released model lease too soon"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || finished_rx.recv().unwrap()),
        )
        .await
        .expect("blocking worker did not exit")
        .unwrap();
        drop(
            tokio::time::timeout(Duration::from_secs(2), lock.lock())
                .await
                .expect("model lease remained locked after worker exit"),
        );
        drop(lock);
        drop(same_lock);
    }

    #[test]
    fn invalid_and_oversized_tokenizer_bodies_are_rejected_without_parse_leaks() {
        assert!(parse_tokenizer(b"not json").is_err());
        assert_eq!(
            parse_tokenizer(&vec![0; TOKENIZER_MAX_BYTES + 1]).unwrap_err(),
            "tokenizer exceeds size limit"
        );
    }
}
