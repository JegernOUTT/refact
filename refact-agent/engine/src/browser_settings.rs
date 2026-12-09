//! Browser settings state: the saved `browser.yaml` model, the process-wide current settings
//! and the redacted settings projection (moved from `http::routers::v1::browser_settings`; the
//! HTTP handlers that edit and reveal the settings stay there).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use uuid::Uuid;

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

    pub fn validate(&self) -> Result<(), String> {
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
pub(crate) static DISK_STATE: Mutex<BTreeMap<PathBuf, ProtectedLaunchRevision>> =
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

pub(crate) fn publish(settings: BrowserSettings) {
    if let Ok(mut guard) = cell().write() {
        crate::wiring::integrations::set_browser_history_enabled(settings.history_enabled);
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

#[derive(Serialize)]
pub(crate) struct ProtectedLaunch<'a> {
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

pub(crate) struct ProtectedLaunchRevision {
    fingerprint: [u8; 32],
    revision: Uuid,
}

pub(crate) fn observe_protected_launch(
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
    pub(crate) settings: BrowserSettings,
    pub(crate) protected_launch_revision: Uuid,
}

pub(crate) fn project_redacted(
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

#[cfg(test)]
mod tests {
    use super::*;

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
