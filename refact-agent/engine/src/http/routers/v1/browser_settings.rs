use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyper::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;

pub const BROWSER_SETTINGS_FILE: &str = "browser.yaml";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct BrowserLaunchSettings {
    pub chrome_path: String,
    pub headless: bool,
    pub chromium_sandbox: bool,
    pub ignore_https_errors: bool,
    pub mask_passwords: bool,
    pub extra_args: Vec<String>,
    pub downloads_dir: String,
    pub proxy_server: String,
    pub proxy_bypass: String,
    pub gpu: refact_browser::BrowserGpuMode,
}

impl Default for BrowserLaunchSettings {
    fn default() -> Self {
        let defaults = refact_browser::BrowserLaunchOptions::default();
        Self {
            chrome_path: String::new(),
            headless: defaults.headless,
            chromium_sandbox: defaults.chromium_sandbox,
            ignore_https_errors: defaults.ignore_https_errors,
            mask_passwords: defaults.mask_passwords,
            extra_args: Vec::new(),
            downloads_dir: String::new(),
            proxy_server: String::new(),
            proxy_bypass: String::new(),
            gpu: defaults.gpu,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct BrowserLifecycleSettings {
    pub idle_timeout_secs: u64,
    pub evict_idle_attached: bool,
    pub monitor_interval_secs: u64,
    pub relaunch_settle_ms: u64,
}

impl Default for BrowserLifecycleSettings {
    fn default() -> Self {
        Self {
            idle_timeout_secs: refact_browser::DEFAULT_IDLE_TIMEOUT.as_secs(),
            evict_idle_attached: false,
            monitor_interval_secs: 10,
            relaunch_settle_ms: 800,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct BrowserViewportSettings {
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
}

impl Default for BrowserViewportSettings {
    fn default() -> Self {
        Self {
            width: 1440,
            height: 900,
            scale_factor: 2.0,
        }
    }
}

impl BrowserViewportSettings {
    fn mobile_default() -> Self {
        Self {
            width: 390,
            height: 844,
            scale_factor: 3.0,
        }
    }

    fn tablet_default() -> Self {
        Self {
            width: 834,
            height: 1112,
            scale_factor: 2.0,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct BrowserViewportGroup {
    pub desktop: BrowserViewportSettings,
    pub mobile: BrowserViewportSettings,
    pub tablet: BrowserViewportSettings,
}

impl Default for BrowserViewportGroup {
    fn default() -> Self {
        Self {
            desktop: BrowserViewportSettings::default(),
            mobile: BrowserViewportSettings::mobile_default(),
            tablet: BrowserViewportSettings::tablet_default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct BrowserTimingSettings {
    pub default_wait_timeout_ms: u64,
    pub max_wait_timeout_ms: u64,
    pub default_poll_interval_ms: u64,
}

impl Default for BrowserTimingSettings {
    fn default() -> Self {
        Self {
            default_wait_timeout_ms: 5_000,
            max_wait_timeout_ms: 60_000,
            default_poll_interval_ms: 200,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct BrowserCaptureSettings {
    pub default_aria_snapshot_chars: usize,
    pub max_aria_snapshot_chars: usize,
    pub max_dom_snapshot_chars: usize,
    pub max_inline_snapshot_bytes: usize,
    pub max_extract_links: usize,
    pub max_extract_table_rows: usize,
    pub default_all_texts: usize,
    pub max_eval_result_chars: usize,
}

impl Default for BrowserCaptureSettings {
    fn default() -> Self {
        Self {
            default_aria_snapshot_chars: 20_000,
            max_aria_snapshot_chars: 100_000,
            max_dom_snapshot_chars: 100_000,
            max_inline_snapshot_bytes: 6 * 1024,
            max_extract_links: 500,
            max_extract_table_rows: 100,
            default_all_texts: 50,
            max_eval_result_chars: 64 * 1024,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct BrowserSettings {
    pub launch: BrowserLaunchSettings,
    pub lifecycle: BrowserLifecycleSettings,
    pub viewport: BrowserViewportGroup,
    pub timing: BrowserTimingSettings,
    pub capture: BrowserCaptureSettings,
    pub history_enabled: bool,
}

impl Default for BrowserSettings {
    fn default() -> Self {
        Self {
            launch: Default::default(),
            lifecycle: Default::default(),
            viewport: Default::default(),
            timing: Default::default(),
            capture: Default::default(),
            history_enabled: true,
        }
    }
}

impl BrowserSettings {
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.lifecycle.idle_timeout_secs)
    }

    pub fn monitor_interval(&self) -> Duration {
        Duration::from_secs(self.lifecycle.monitor_interval_secs)
    }

    pub fn relaunch_settle(&self) -> Duration {
        Duration::from_millis(self.lifecycle.relaunch_settle_ms)
    }

    pub fn to_launch_options(&self) -> refact_browser::BrowserLaunchOptions {
        let launch = &self.launch;
        refact_browser::BrowserLaunchOptions {
            headless: launch.headless,
            chrome_path: (!launch.chrome_path.is_empty())
                .then(|| PathBuf::from(launch.chrome_path.clone())),
            idle_timeout: Some(self.idle_timeout()),
            mask_passwords: launch.mask_passwords,
            extra_args: launch.extra_args.clone(),
            chromium_sandbox: launch.chromium_sandbox,
            proxy: (!launch.proxy_server.is_empty()).then(|| refact_browser::BrowserProxyOptions {
                server: launch.proxy_server.clone(),
                bypass: (!launch.proxy_bypass.is_empty()).then(|| launch.proxy_bypass.clone()),
            }),
            downloads_dir: (!launch.downloads_dir.is_empty())
                .then(|| PathBuf::from(launch.downloads_dir.clone())),
            ignore_https_errors: launch.ignore_https_errors,
            evict_idle_attached: self.lifecycle.evict_idle_attached,
            gpu: launch.gpu,
            ..Default::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.lifecycle.idle_timeout_secs == 0 {
            return Err("lifecycle.idle_timeout_secs must be at least 1".to_string());
        }
        if self.lifecycle.monitor_interval_secs == 0 {
            return Err("lifecycle.monitor_interval_secs must be at least 1".to_string());
        }
        for (label, viewport) in [
            ("desktop", &self.viewport.desktop),
            ("mobile", &self.viewport.mobile),
            ("tablet", &self.viewport.tablet),
        ] {
            if viewport.width == 0 || viewport.height == 0 {
                return Err(format!(
                    "viewport.{label} width and height must be at least 1"
                ));
            }
            if !(0.1..=8.0).contains(&viewport.scale_factor) {
                return Err(format!(
                    "viewport.{label}.scale_factor must be between 0.1 and 8.0"
                ));
            }
        }
        if self.timing.default_wait_timeout_ms == 0 || self.timing.max_wait_timeout_ms == 0 {
            return Err("timing values must be at least 1ms".to_string());
        }
        if self.timing.default_wait_timeout_ms > self.timing.max_wait_timeout_ms {
            return Err(
                "timing.default_wait_timeout_ms cannot exceed timing.max_wait_timeout_ms"
                    .to_string(),
            );
        }
        if self.timing.default_poll_interval_ms == 0 {
            return Err("timing.default_poll_interval_ms must be at least 1".to_string());
        }
        if self.capture.default_aria_snapshot_chars > self.capture.max_aria_snapshot_chars {
            return Err(
                "capture.default_aria_snapshot_chars cannot exceed capture.max_aria_snapshot_chars"
                    .to_string(),
            );
        }
        let zero_capture = [
            (
                "default_aria_snapshot_chars",
                self.capture.default_aria_snapshot_chars,
            ),
            (
                "max_aria_snapshot_chars",
                self.capture.max_aria_snapshot_chars,
            ),
            (
                "max_dom_snapshot_chars",
                self.capture.max_dom_snapshot_chars,
            ),
            (
                "max_inline_snapshot_bytes",
                self.capture.max_inline_snapshot_bytes,
            ),
            ("max_extract_links", self.capture.max_extract_links),
            (
                "max_extract_table_rows",
                self.capture.max_extract_table_rows,
            ),
            ("default_all_texts", self.capture.default_all_texts),
        ];
        for (label, value) in zero_capture {
            if value == 0 {
                return Err(format!("capture.{label} must be at least 1"));
            }
        }
        Ok(())
    }
}

static CURRENT: OnceLock<RwLock<Arc<BrowserSettings>>> = OnceLock::new();
static DISK_STATE: Mutex<BTreeMap<PathBuf, ProtectedLaunchRevision>> =
    Mutex::const_new(BTreeMap::new());

fn cell() -> &'static RwLock<Arc<BrowserSettings>> {
    CURRENT.get_or_init(|| RwLock::new(Arc::new(BrowserSettings::default())))
}

pub fn current() -> Arc<BrowserSettings> {
    cell()
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_else(|_| Arc::new(BrowserSettings::default()))
}

fn publish(settings: BrowserSettings) {
    if let Ok(mut guard) = cell().write() {
        crate::integrations::browser_shell::history::set_enabled(settings.history_enabled);
        *guard = Arc::new(settings);
    }
}

pub fn settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join(BROWSER_SETTINGS_FILE)
}

pub async fn load_from_disk(config_dir: &Path) -> BrowserSettings {
    let path = settings_path(config_dir);
    match tokio::fs::read_to_string(&path).await {
        Ok(raw) => match serde_yaml::from_str::<BrowserSettings>(&raw) {
            Ok(settings) if settings.validate().is_ok() => settings,
            Ok(_) => {
                tracing::warn!(
                    "browser settings in {} failed validation, using defaults",
                    path.display()
                );
                BrowserSettings::default()
            }
            Err(_) => {
                tracing::warn!(
                    "invalid browser settings YAML in {}, using defaults",
                    path.display()
                );
                BrowserSettings::default()
            }
        },
        Err(_) => BrowserSettings::default(),
    }
}

pub async fn refresh_from_disk(config_dir: &Path) -> Arc<BrowserSettings> {
    let _guard = DISK_STATE.lock().await;
    publish(load_from_disk(config_dir).await);
    current()
}

pub async fn init_from_disk(config_dir: &Path) -> Arc<BrowserSettings> {
    let path = settings_path(config_dir);
    let present = tokio::fs::metadata(&path).await.is_ok();
    let settings = refresh_from_disk(config_dir).await;
    if present {
        tracing::info!("browser settings loaded from {}", path.display());
    } else {
        tracing::info!(
            "browser settings file absent at {}, using defaults",
            path.display()
        );
    }
    settings
}

fn bad_request(message: impl Into<String>) -> ScratchError {
    ScratchError::new(StatusCode::BAD_REQUEST, message.into())
}

fn server_error(message: impl Into<String>) -> ScratchError {
    ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, message.into())
}

async fn lock_browser_settings(config_dir: &Path) -> Result<fs::File, ScratchError> {
    let config_dir = config_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&config_dir)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(config_dir.join(".browser.yaml.lock"))?;
        file.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => std::io::Error::from(std::io::ErrorKind::WouldBlock),
            fs::TryLockError::Error(error) => error,
        })?;
        Ok::<_, std::io::Error>(file)
    })
    .await
    .map_err(|_| server_error("Browser settings lock task failed."))?
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::WouldBlock => ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Another save is in progress. Try again.".into(),
        ),
        _ => server_error("Cannot lock saved browser settings."),
    })
}

#[derive(Serialize)]
struct ProtectedLaunch<'a> {
    extra_args: &'a [String],
    proxy_server: &'a str,
    proxy_bypass: &'a str,
}

impl<'a> From<&'a BrowserLaunchSettings> for ProtectedLaunch<'a> {
    fn from(launch: &'a BrowserLaunchSettings) -> Self {
        Self {
            extra_args: &launch.extra_args,
            proxy_server: &launch.proxy_server,
            proxy_bypass: &launch.proxy_bypass,
        }
    }
}

struct ProtectedLaunchRevision {
    fingerprint: [u8; 32],
    revision: Uuid,
}

fn observe_protected_launch(
    state: &mut BTreeMap<PathBuf, ProtectedLaunchRevision>,
    config_dir: &Path,
    launch: &BrowserLaunchSettings,
) -> Uuid {
    let encoded = serde_json::to_vec(&ProtectedLaunch::from(launch))
        .expect("strings always serialize to JSON");
    let fingerprint: [u8; 32] = Sha256::digest(encoded).into();
    let entry = state
        .entry(config_dir.to_path_buf())
        .or_insert_with(|| ProtectedLaunchRevision {
            fingerprint,
            revision: Uuid::new_v4(),
        });
    if entry.fingerprint != fingerprint {
        entry.fingerprint = fingerprint;
        entry.revision = Uuid::new_v4();
    }
    entry.revision
}

#[derive(Serialize)]
pub(crate) struct BrowserSettingsProjection {
    #[serde(flatten)]
    settings: BrowserSettings,
    protected_launch_revision: Uuid,
}

fn project_redacted(
    mut settings: BrowserSettings,
    protected_launch_revision: Uuid,
) -> BrowserSettingsProjection {
    settings.launch.extra_args.clear();
    settings.launch.proxy_server.clear();
    settings.launch.proxy_bypass.clear();
    BrowserSettingsProjection {
        settings,
        protected_launch_revision,
    }
}

pub(crate) async fn load_projection(config_dir: &Path) -> BrowserSettingsProjection {
    let mut state = DISK_STATE.lock().await;
    let settings = load_from_disk(config_dir).await;
    let revision = observe_protected_launch(&mut state, config_dir, &settings.launch);
    publish(settings.clone());
    project_redacted(settings, revision)
}

fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), ScratchError> {
    super::work::authorize(app, headers).map_err(|_| {
        ScratchError::new(
            StatusCode::UNAUTHORIZED,
            "Browser settings authorization required".into(),
        )
    })
}

async fn saved_settings(config_dir: &Path) -> Result<BrowserSettings, ScratchError> {
    match tokio::fs::read_to_string(settings_path(config_dir)).await {
        Ok(raw) => serde_yaml::from_str::<BrowserSettings>(&raw)
            .ok()
            .filter(|settings| settings.validate().is_ok())
            .ok_or_else(|| {
                bad_request("Saved browser.yaml is invalid; correct it before editing.")
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(BrowserSettings::default())
        }
        Err(_) => Err(server_error("Cannot read saved browser settings.")),
    }
}

pub async fn handle_v1_browser_settings_reveal_launch(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ScratchError> {
    authorize(&app, &headers)?;
    let config_dir = &app.gcx.config_dir;
    let mut state = DISK_STATE.lock().await;
    let settings = saved_settings(config_dir).await?;
    let revision = observe_protected_launch(&mut state, config_dir, &settings.launch);
    let launch = ProtectedLaunch::from(&settings.launch);
    Ok((
        [(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        )],
        Json(serde_json::json!({ "revision": revision, "launch": launch })),
    )
        .into_response())
}

fn merge_patch(current: &mut Value, patch: Value) {
    match (current, patch) {
        (Value::Object(current), Value::Object(patch)) => {
            for (key, value) in patch {
                merge_patch(current.entry(key).or_insert(Value::Null), value);
            }
        }
        (current, patch) => *current = patch,
    }
}

fn patch_settings(
    settings: &BrowserSettings,
    current_revision: Uuid,
    mut patch: Value,
) -> Result<BrowserSettings, ScratchError> {
    let invalid = || {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid browser settings payload.".into(),
        )
    };
    let fields = patch.as_object_mut().ok_or_else(invalid)?;
    let revision = fields.remove("protected_launch_revision");
    if fields
        .get("history_enabled")
        .is_some_and(|enabled| !enabled.is_boolean())
        || fields
            .iter()
            .any(|(key, section)| key != "history_enabled" && !section.is_object())
        || fields
            .get("viewport")
            .and_then(Value::as_object)
            .is_some_and(|devices| devices.values().any(|device| !device.is_object()))
    {
        return Err(invalid());
    }
    if fields
        .get("launch")
        .and_then(Value::as_object)
        .is_some_and(|launch| {
            ["extra_args", "proxy_server", "proxy_bypass"]
                .into_iter()
                .any(|key| launch.contains_key(key))
        })
    {
        let expected = current_revision.to_string();
        if revision.as_ref().and_then(Value::as_str) != Some(expected.as_str()) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Private launch settings changed or were not revealed. Reveal them again before saving.".into(),
            ));
        }
    }
    let mut updated = serde_json::to_value(settings)
        .map_err(|_| server_error("Cannot serialize browser settings."))?;
    merge_patch(&mut updated, patch);
    serde_json::from_value(updated).map_err(|_| invalid())
}

pub async fn handle_v1_browser_settings_post(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: hyper::body::Bytes,
) -> Result<StatusCode, ScratchError> {
    authorize(&app, &headers)?;
    let patch = serde_json::from_slice::<Value>(&body).map_err(|_| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid browser settings payload.".into(),
        )
    })?;
    let config_dir = &app.gcx.config_dir;
    let mut state = DISK_STATE.lock().await;
    let lock = lock_browser_settings(config_dir).await?;
    let settings = saved_settings(config_dir).await?;
    let revision = observe_protected_launch(&mut state, config_dir, &settings.launch);
    let updated = patch_settings(&settings, revision, patch)?;
    write_browser_settings(config_dir, &updated, lock).await?;
    observe_protected_launch(&mut state, config_dir, &updated.launch);
    crate::event_bus::metadata::changed(&app.gcx);
    Ok(StatusCode::NO_CONTENT)
}

/// Validates, writes and publishes browser settings for the next browser launch.
pub(crate) async fn save_browser_settings(
    config_dir: &Path,
    settings: &BrowserSettings,
) -> Result<(), ScratchError> {
    let mut state = DISK_STATE.lock().await;
    let lock = lock_browser_settings(config_dir).await?;
    write_browser_settings(config_dir, settings, lock).await?;
    observe_protected_launch(&mut state, config_dir, &settings.launch);
    Ok(())
}

async fn write_browser_settings(
    config_dir: &Path,
    settings: &BrowserSettings,
    lock: fs::File,
) -> Result<(), ScratchError> {
    settings.validate().map_err(bad_request)?;
    let config_dir = config_dir.to_path_buf();
    let yaml = serde_yaml::to_string(settings)
        .map_err(|_| server_error("Cannot serialize browser settings."))?;
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        let mut temp = tempfile::NamedTempFile::new_in(&config_dir)?;
        temp.write_all(yaml.as_bytes())?;
        temp.flush()?;
        temp.persist(settings_path(&config_dir))?;
        Ok::<_, std::io::Error>(())
    })
    .await
    .map_err(|_| server_error("Browser settings write task failed."))?
    .map_err(|_| server_error("Cannot write browser settings."))?;
    publish(settings.clone());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::post;
    use axum::Router;
    use serde_json::json;
    use tower::ServiceExt;

    #[tokio::test]
    async fn settings_file_lock_prevents_overlapping_worker_writes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        let guard = lock_browser_settings(config_dir).await.unwrap();
        assert_eq!(
            lock_browser_settings(config_dir)
                .await
                .unwrap_err()
                .status_code,
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(guard);
        assert!(lock_browser_settings(config_dir).await.is_ok());
    }

    #[tokio::test]
    async fn explicit_launch_read_and_save_scope_private_settings() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            config_dir.clone(),
        )
        .await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("browser-token".into());
        let app = AppState::from_gcx(gcx).await;
        let router = Router::new()
            .route("/settings", post(handle_v1_browser_settings_post))
            .route("/reveal", post(handle_v1_browser_settings_reveal_launch))
            .with_state(app);
        let send = |path: &str, origin: Option<&str>, token: Option<&str>, payload: Value| {
            let mut request = Request::post(path).header(header::HOST, "127.0.0.1:8001");
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            router
                .clone()
                .oneshot(request.body(Body::from(payload.to_string())).unwrap())
        };
        let origin = Some("http://127.0.0.1:8001");
        let token = Some("browser-token");
        let mut settings = BrowserSettings::default();
        settings.launch.extra_args = vec!["--lang=en".into()];
        settings.launch.proxy_server = "http://test:fixture@proxy.test:80".into();
        settings.launch.proxy_bypass = "example.test".into();
        tokio::fs::write(
            settings_path(&config_dir),
            serde_yaml::to_string(&settings).unwrap(),
        )
        .await
        .unwrap();

        for path in ["/reveal", "/settings"] {
            for (origin, token, status) in [
                (origin, None, StatusCode::UNAUTHORIZED),
                (origin, Some("wrong"), StatusCode::UNAUTHORIZED),
            ] {
                let response = send(path, origin, token, json!({})).await.unwrap();
                assert_eq!(response.status(), status);
                let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
                assert!(!String::from_utf8_lossy(&body).contains("fixture@"));
            }
        }

        let initial = load_projection(&config_dir).await;
        let redacted = serde_json::to_value(&initial).unwrap();
        assert_eq!(redacted["launch"]["extra_args"], json!([]));
        assert_eq!(redacted["launch"]["proxy_server"], "");
        assert_eq!(redacted["launch"]["proxy_bypass"], "");
        assert!(!redacted.to_string().contains("fixture@"));

        let response = send("/reveal", origin, token, json!({})).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let revealed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(revealed["revision"], redacted["protected_launch_revision"]);
        assert_eq!(
            revealed["launch"],
            json!(ProtectedLaunch::from(&settings.launch))
        );
        assert_eq!(revealed.as_object().unwrap().len(), 2);

        let response = send(
            "/settings",
            origin,
            token,
            json!({"lifecycle":{"idle_timeout_secs":900}}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(hyper::body::to_bytes(response.into_body())
            .await
            .unwrap()
            .is_empty());
        let public_edit = load_projection(&config_dir).await;
        assert_eq!(
            public_edit.protected_launch_revision,
            initial.protected_launch_revision
        );
        settings.lifecycle.idle_timeout_secs = 900;
        assert_eq!(saved_settings(&config_dir).await.unwrap(), settings);

        let response = send(
            "/settings",
            origin,
            token,
            json!({"launch":{"proxy_bypass":""}}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(saved_settings(&config_dir).await.unwrap(), settings);

        let patch = json!({"launch":{"proxy_bypass":""}, "protected_launch_revision": revealed["revision"]});
        let response = send("/settings", origin, token, patch.clone())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        settings.launch.proxy_bypass.clear();
        assert_eq!(saved_settings(&config_dir).await.unwrap(), settings);
        let private_edit = load_projection(&config_dir).await;
        assert_ne!(
            private_edit.protected_launch_revision,
            initial.protected_launch_revision
        );
        let response = send("/settings", origin, token, patch).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        settings.launch.extra_args.push("--lang=de".into());
        tokio::fs::write(
            settings_path(&config_dir),
            serde_yaml::to_string(&settings).unwrap(),
        )
        .await
        .unwrap();
        let disk_edit = load_projection(&config_dir).await;
        assert_ne!(
            disk_edit.protected_launch_revision,
            private_edit.protected_launch_revision
        );
        assert!(disk_edit.settings.launch.extra_args.is_empty());
    }

    #[test]
    fn history_switch_round_trips_through_a_patch_and_the_projection() {
        let settings = BrowserSettings::default();
        let revision = Uuid::new_v4();
        let off = patch_settings(&settings, revision, json!({"history_enabled": false})).unwrap();
        assert!(!off.history_enabled);
        assert_eq!(
            BrowserSettings {
                history_enabled: true,
                ..off.clone()
            },
            settings,
            "the switch changes nothing else"
        );
        let projected = serde_json::to_value(project_redacted(off.clone(), revision)).unwrap();
        assert_eq!(projected["history_enabled"], false);
        let on = patch_settings(&off, revision, json!({"history_enabled": true})).unwrap();
        assert!(on.history_enabled);
        for invalid in [
            json!({"history_enabled": "no"}),
            json!({"history_enabled": null}),
            json!({"lifecycle": 900}),
        ] {
            assert_eq!(
                patch_settings(&settings, revision, invalid)
                    .unwrap_err()
                    .status_code,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }

    #[test]
    fn defaults_mirror_the_launch_option_defaults() {
        let settings = BrowserSettings::default();
        let options = settings.to_launch_options();
        let defaults = refact_browser::BrowserLaunchOptions::default();
        assert_eq!(options.headless, defaults.headless);
        assert_eq!(options.chromium_sandbox, defaults.chromium_sandbox);
        assert_eq!(options.ignore_https_errors, defaults.ignore_https_errors);
        assert_eq!(options.mask_passwords, defaults.mask_passwords);
        assert_eq!(
            options.idle_timeout,
            Some(refact_browser::DEFAULT_IDLE_TIMEOUT)
        );
    }

    #[test]
    fn validation_rejects_inconsistent_values() {
        let mut settings = BrowserSettings::default();
        settings.timing.default_wait_timeout_ms = settings.timing.max_wait_timeout_ms + 1;
        assert!(settings.validate().is_err());

        let mut settings = BrowserSettings::default();
        settings.lifecycle.idle_timeout_secs = 0;
        assert!(settings.validate().is_err());

        let mut settings = BrowserSettings::default();
        settings.viewport.mobile.scale_factor = 0.0;
        assert!(settings.validate().is_err());

        let mut settings = BrowserSettings::default();
        settings.capture.default_all_texts = 0;
        assert!(settings.validate().is_err());

        assert!(BrowserSettings::default().validate().is_ok());
    }
}

#[cfg(test)]
mod history_setting_tests {
    use super::*;

    #[test]
    fn history_is_enabled_for_existing_settings_and_can_be_disabled() {
        assert!(
            serde_yaml::from_str::<BrowserSettings>("{}")
                .unwrap()
                .history_enabled
        );
        let off = serde_json::from_str::<BrowserSettings>(r#"{"history_enabled":false}"#).unwrap();
        assert!(!off.history_enabled);
        assert_eq!(serde_json::to_value(off).unwrap()["history_enabled"], false);
    }
}
