use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::types::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use refact_chat_api::WindowBounds;

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

pub const TRANSPORT_READ_TIMEOUT: Duration = Duration::from_secs(86_400);

/// headless_chrome 1.0.20 hardcodes `--verbose --log-level=0` ahead of every launch, so the
/// `--log-level=2` here (later on the command line, so it wins) is what actually quiets logging;
/// the matching ignored defaults only take effect if the launcher moves them into DEFAULT_ARGS.
pub const MANDATORY_CHROME_ARGS: [&str; 8] = [
    "--no-restore-last-session",
    "--no-first-run",
    "--no-startup-window",
    "--disable-blink-features=AutomationControlled",
    "--no-default-browser-check",
    "--disable-search-engine-choice-screen",
    "--disable-back-forward-cache",
    "--log-level=2",
];

pub const IGNORED_CHROME_DEFAULT_ARGS: [&str; 4] = [
    "--enable-automation",
    "--enable-features=NetworkService,NetworkServiceInProcess",
    "--verbose",
    "--log-level=0",
];

pub const SOFTWARE_GPU_CHROME_ARGS: [&str; 3] = [
    "--use-gl=angle",
    "--use-angle=swiftshader",
    "--enable-unsafe-swiftshader",
];

pub const HARDWARE_GPU_CHROME_ARGS: [&str; 1] = ["--ignore-gpu-blocklist"];
const HEADLESS_LINUX_HARDWARE_CHROME_ARGS: [&str; 2] = ["--use-gl=angle", "--use-angle=gl-egl"];
const GPU_INFO_TIMEOUT: Duration = Duration::from_millis(250);

#[cfg(target_os = "linux")]
fn has_usable_render_node() -> bool {
    has_usable_render_node_in(std::path::Path::new("/dev/dri"))
}

#[cfg(target_os = "linux")]
fn has_usable_render_node_in(directory: &std::path::Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    std::fs::read_dir(directory).is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            let name = entry.file_name();
            is_drm_render_node_name(name.as_encoded_bytes())
                && entry.file_type().is_ok_and(|kind| kind.is_char_device())
                && std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
                    .open(entry.path())
                    .is_ok()
        })
    })
}

#[cfg(target_os = "linux")]
fn is_drm_render_node_name(name: &[u8]) -> bool {
    name.strip_prefix(b"renderD")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.iter().all(u8::is_ascii_digit))
}

#[cfg(not(target_os = "linux"))]
fn has_usable_render_node() -> bool {
    false
}

#[derive(Debug, Serialize)]
struct GetGpuInfo {}

// The generated response omits the CDP dictionaries (featureStatus and auxAttributes).
impl Method for GetGpuInfo {
    const NAME: &'static str = "SystemInfo.getInfo";
    type ReturnObject = Value;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserGpuMode {
    #[default]
    Disabled,
    Software,
    Hardware,
}

impl BrowserGpuMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "disabled" | "off" | "false" | "none" => Ok(Self::Disabled),
            "software" | "swiftshader" | "angle" => Ok(Self::Software),
            "hardware" | "on" | "true" | "gpu" => Ok(Self::Hardware),
            other => Err(format!(
                "unsupported gpu mode `{other}`; expected disabled, software or hardware"
            )),
        }
    }

    pub fn enables_gpu(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Software => "software",
            Self::Hardware => "hardware",
        }
    }

    fn chrome_args(self) -> &'static [&'static str] {
        match self {
            Self::Disabled => &[],
            Self::Software => &SOFTWARE_GPU_CHROME_ARGS,
            Self::Hardware => &HARDWARE_GPU_CHROME_ARGS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserProxyOptions {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserLaunchOptions {
    pub headless: bool,
    #[serde(skip)]
    pub restore_last_session: bool,
    pub window_bounds: Option<WindowBounds>,
    pub chrome_path: Option<PathBuf>,
    pub idle_timeout: Option<Duration>,
    pub mask_passwords: bool,
    pub extra_args: Vec<String>,
    pub chromium_sandbox: bool,
    pub proxy: Option<BrowserProxyOptions>,
    pub downloads_dir: Option<PathBuf>,
    pub ignore_https_errors: bool,
    pub evict_idle_attached: bool,
    pub gpu: BrowserGpuMode,
}

impl Default for BrowserLaunchOptions {
    fn default() -> Self {
        Self {
            headless: false,
            restore_last_session: false,
            window_bounds: None,
            chrome_path: None,
            idle_timeout: None,
            mask_passwords: true,
            extra_args: Vec::new(),
            chromium_sandbox: true,
            proxy: None,
            downloads_dir: None,
            ignore_https_errors: true,
            evict_idle_attached: false,
            gpu: BrowserGpuMode::Disabled,
        }
    }
}

impl BrowserLaunchOptions {
    pub fn headless(headless: bool) -> Self {
        Self {
            headless,
            ..Self::default()
        }
    }

    pub fn idle_timeout_or_default(&self) -> Duration {
        self.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT)
    }

    pub fn transport_read_timeout(&self) -> Duration {
        TRANSPORT_READ_TIMEOUT
    }

    pub fn window_size(&self) -> Option<(u32, u32)> {
        self.window_bounds
            .as_ref()
            .map(|bounds| (bounds.width, bounds.height))
    }

    pub fn chrome_args(&self) -> Vec<OsString> {
        self.chrome_args_for_platform(cfg!(target_os = "linux"), has_usable_render_node)
    }

    fn chrome_args_for_platform(
        &self,
        is_linux: bool,
        has_usable_render_node: impl FnOnce() -> bool,
    ) -> Vec<OsString> {
        let mut args: Vec<OsString> = MANDATORY_CHROME_ARGS
            .iter()
            .copied()
            .filter(|arg| {
                !self.restore_last_session
                    || !matches!(*arg, "--no-restore-last-session" | "--no-startup-window")
            })
            .map(OsString::from)
            .collect();
        if self.restore_last_session {
            args.push(OsString::from("--restore-last-session"));
        }
        if let Some(bounds) = &self.window_bounds {
            args.push(OsString::from(format!(
                "--window-position={},{}",
                bounds.x, bounds.y
            )));
        }
        if let Some(bypass) = self.proxy.as_ref().and_then(|proxy| proxy.bypass.as_ref()) {
            args.push(OsString::from(format!("--proxy-bypass-list={bypass}")));
        }
        args.extend(self.gpu.chrome_args().iter().map(OsString::from));
        if self.gpu == BrowserGpuMode::Hardware
            && self.headless
            && is_linux
            && has_usable_render_node()
        {
            args.extend(HEADLESS_LINUX_HARDWARE_CHROME_ARGS.map(OsString::from));
        }
        args.extend(self.extra_args.iter().map(OsString::from));
        args
    }

    pub(crate) fn log_gpu_info(&self, browser: &headless_chrome::Browser, runtime_id: &str) {
        self.log_gpu_info_with(runtime_id, || browser.call_method(GetGpuInfo {}));
    }

    fn log_gpu_info_with<E>(&self, runtime_id: &str, probe: impl FnOnce() -> Result<Value, E>) {
        let deadline = Instant::now() + GPU_INFO_TIMEOUT;
        if CommandDeadlineGuard::current_deadline()
            .is_some_and(|outer| outer <= deadline + Duration::from_millis(50))
        {
            tracing::info!(
                runtime_id,
                reason = "insufficient time remaining",
                "Chrome GPU diagnostics unavailable at launch"
            );
            return;
        }
        let _deadline = CommandDeadlineGuard::new(deadline);
        let Ok(info) = probe() else {
            tracing::info!(
                runtime_id,
                reason = "probe failed or timed out",
                "Chrome GPU diagnostics unavailable at launch"
            );
            return;
        };
        let gpu = &info["gpu"];
        let features = &gpu["featureStatus"];
        let compositing = features["gpu_compositing"].as_str();
        let webgl = features["webgl"].as_str().unwrap_or("unknown");
        let gl = &gpu["auxAttributes"];
        let primary = &gpu["devices"][0];
        tracing::info!(
            runtime_id,
            requested_gpu = self.gpu.label(),
            webgl,
            gpu_compositing = %compositing.unwrap_or("unknown"),
            rasterization = %features["rasterization"].as_str().unwrap_or("unknown"),
            gl_vendor = ?gl["glVendor"].as_str(),
            gl_renderer = ?gl["glRenderer"].as_str(),
            primary_gpu_vendor_id = ?primary["vendorId"].as_number(),
            primary_gpu_device_id = ?primary["deviceId"].as_number(),
            primary_gpu_vendor_string = ?primary["vendorString"].as_str(),
            primary_gpu_device_string = ?primary["deviceString"].as_str(),
            driver_vendor = ?primary["driverVendor"].as_str(),
            driver_version = ?primary["driverVersion"].as_str(),
            "Chrome GPU diagnostics at launch"
        );
        if self.gpu == BrowserGpuMode::Hardware {
            match compositing {
                Some("enabled") => {}
                Some(status) => tracing::warn!(
                    runtime_id,
                    gpu_compositing = status,
                    "Hardware GPU mode requested, but Chrome GPU compositing is not enabled; \
                     WebGL may be disabled or software-only; \
                     switch GPU mode to software for CPU WebGL"
                ),
                None => tracing::info!(
                    runtime_id,
                    "Hardware GPU mode requested, but Chrome GPU compositing status is unknown"
                ),
            }
        }
    }

    pub fn ignored_default_args(&self) -> Vec<OsString> {
        IGNORED_CHROME_DEFAULT_ARGS
            .iter()
            .map(OsString::from)
            .collect()
    }

    pub fn mode_label(&self) -> &'static str {
        if self.headless {
            "headless"
        } else {
            "headed"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    type Fields = BTreeMap<String, String>;
    type GpuLog = (Level, Fields);

    struct LogFields<'a>(&'a mut Fields);

    impl Visit for LogFields<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
    }

    #[derive(Default)]
    struct GpuLogs(Mutex<Vec<GpuLog>>);

    impl Subscriber for GpuLogs {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn event(&self, event: &Event<'_>) {
            let mut fields = Fields::new();
            event.record(&mut LogFields(&mut fields));
            self.0
                .lock()
                .unwrap()
                .push((*event.metadata().level(), fields));
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    fn gpu_logs(result: Result<Value, &str>) -> Vec<GpuLog> {
        let dispatch = tracing::Dispatch::new(GpuLogs::default());
        tracing::dispatcher::with_default(&dispatch, || {
            BrowserLaunchOptions {
                gpu: BrowserGpuMode::Hardware,
                ..BrowserLaunchOptions::default()
            }
            .log_gpu_info_with("test-runtime", || result);
        });
        let mut logs = dispatch
            .downcast_ref::<GpuLogs>()
            .unwrap()
            .0
            .lock()
            .unwrap();
        std::mem::take(&mut *logs)
    }

    #[test]
    fn hardware_gpu_remediation_does_not_depend_on_webgl_status() {
        for compositing in ["disabled_software", "disabled_off", "unavailable_software"] {
            for webgl in ["enabled", "unavailable_software", "disabled_off"] {
                let logs = gpu_logs(Ok(serde_json::json!({"gpu":{"featureStatus":{
                    "gpu_compositing": compositing, "webgl": webgl
                }}})));
                let [(Level::INFO, _), (Level::WARN, warning)] = logs.as_slice() else {
                    panic!("expected diagnostics followed by a warning, got {logs:?}");
                };
                assert_eq!(warning["gpu_compositing"], format!("{compositing:?}"));
                assert_eq!(
                    warning["message"],
                    "Hardware GPU mode requested, but Chrome GPU compositing is not enabled; \
                     WebGL may be disabled or software-only; \
                     switch GPU mode to software for CPU WebGL"
                );
            }
        }
    }

    #[test]
    fn gpu_probe_is_skipped_when_the_launch_deadline_is_too_close() {
        let probed = std::cell::Cell::new(false);
        let dispatch = tracing::Dispatch::new(GpuLogs::default());
        tracing::dispatcher::with_default(&dispatch, || {
            let _outer = CommandDeadlineGuard::new(Instant::now() + Duration::from_millis(100));
            BrowserLaunchOptions {
                gpu: BrowserGpuMode::Hardware,
                ..BrowserLaunchOptions::default()
            }
            .log_gpu_info_with("test-runtime", || {
                probed.set(true);
                Ok::<_, &str>(Value::Null)
            });
        });
        assert!(!probed.get(), "the probe ran without enough launch budget");
        let logs = dispatch
            .downcast_ref::<GpuLogs>()
            .unwrap()
            .0
            .lock()
            .unwrap();
        let [(Level::INFO, fields)] = logs.as_slice() else {
            panic!("expected one informational skip record, got {logs:?}");
        };
        assert_eq!(fields["reason"], "\"insufficient time remaining\"");
    }

    #[test]
    fn missing_compositing_status_is_reported_as_unknown_without_a_warning() {
        let logs = gpu_logs(Ok(
            serde_json::json!({"gpu":{"featureStatus":{"webgl":"enabled"}}}),
        ));
        let [(Level::INFO, _), (Level::INFO, unknown)] = logs.as_slice() else {
            panic!("expected only informational diagnostics, got {logs:?}");
        };
        assert_eq!(
            unknown["message"],
            "Hardware GPU mode requested, but Chrome GPU compositing status is unknown"
        );
    }

    #[test]
    fn gpu_diagnostics_log_only_allowlisted_fields_from_the_primary_device() {
        let logs = gpu_logs(Ok(serde_json::json!({
            "commandLine": "do-not-log-cmdline",
            "gpu": {
                "featureStatus": {"gpu_compositing":"enabled"},
                "auxAttributes": {"glVendor":"fixture-gl", "glRenderer":"fixture-renderer"},
                "devices": [{
                    "vendorId": 1000, "deviceId": 2000.0,
                    "vendorString":"fixture-vendor", "deviceString":"fixture-device",
                    "driverVendor":"fixture-driver", "driverVersion":"9.9"
                }, {"deviceString":"do-not-log-secondary"}]
            }
        })));
        let [(Level::INFO, fields)] = logs.as_slice() else {
            panic!("expected one informational record, got {logs:?}");
        };
        for (field, value) in [
            ("primary_gpu_vendor_id", "Some(Number(1000))"),
            ("primary_gpu_device_id", "Some(Number(2000.0))"),
            ("primary_gpu_vendor_string", "Some(\"fixture-vendor\")"),
            ("primary_gpu_device_string", "Some(\"fixture-device\")"),
            ("driver_vendor", "Some(\"fixture-driver\")"),
            ("driver_version", "Some(\"9.9\")"),
            ("gl_vendor", "Some(\"fixture-gl\")"),
            ("gl_renderer", "Some(\"fixture-renderer\")"),
        ] {
            assert_eq!(fields[field], value, "wrong field {field}");
        }
        assert!(!format!("{fields:?}").contains("do-not-log-"));
    }

    #[test]
    fn failed_gpu_probe_is_logged_at_info_without_raw_error() {
        let logs = gpu_logs(Err("do-not-log-probe-error"));
        let [(Level::INFO, fields)] = logs.as_slice() else {
            panic!("expected one informational failure record, got {logs:?}");
        };
        assert_eq!(
            fields["message"],
            "Chrome GPU diagnostics unavailable at launch"
        );
        assert_eq!(fields["reason"], "\"probe failed or timed out\"");
        assert!(!format!("{fields:?}").contains("do-not-log-probe-error"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn render_node_names_require_a_numeric_suffix() {
        assert!(is_drm_render_node_name(b"renderD128"));
        for name in ["renderD", "renderDx", "card0"] {
            assert!(!is_drm_render_node_name(name.as_bytes()), "accepted {name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn render_node_scan_rejects_a_regular_file_named_renderd128() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::File::create(dir.path().join("renderD128")).unwrap();
        assert!(!has_usable_render_node_in(dir.path()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn render_node_scan_rejects_a_symlink_to_a_character_device() {
        use std::os::unix::fs::{symlink, FileTypeExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("renderD128");
        symlink("/dev/null", &path).unwrap();
        assert!(std::fs::metadata(&path)
            .unwrap()
            .file_type()
            .is_char_device());
        assert!(!has_usable_render_node_in(dir.path()));
    }

    fn args_of(options: &BrowserLaunchOptions) -> Vec<String> {
        options
            .chrome_args()
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn defaults_preserve_todays_launch_behaviour() {
        let options = BrowserLaunchOptions::default();

        assert!(options.chromium_sandbox);
        assert!(options.ignore_https_errors);
        assert!(options.mask_passwords);
        assert!(!options.headless);
        assert!(options.proxy.is_none());
        assert!(options.extra_args.is_empty());
        assert!(options.downloads_dir.is_none());
        assert_eq!(options.idle_timeout_or_default(), DEFAULT_IDLE_TIMEOUT);
        assert_eq!(options.transport_read_timeout(), TRANSPORT_READ_TIMEOUT);
        assert_eq!(options.window_size(), None);
        assert_eq!(args_of(&options), MANDATORY_CHROME_ARGS.to_vec());
    }

    #[test]
    fn gpu_launch_args_are_scoped_to_mode_headlessness_and_platform() {
        use BrowserGpuMode::*;

        for (gpu, headless, is_linux, usable_render_node, expected) in [
            (Disabled, true, true, None, &[][..]),
            (
                Software,
                true,
                true,
                None,
                &[
                    "--use-gl=angle",
                    "--use-angle=swiftshader",
                    "--enable-unsafe-swiftshader",
                ][..],
            ),
            (Hardware, false, true, None, &["--ignore-gpu-blocklist"][..]),
            (
                Hardware,
                false,
                false,
                None,
                &["--ignore-gpu-blocklist"][..],
            ),
            (Hardware, true, false, None, &["--ignore-gpu-blocklist"][..]),
            (
                Hardware,
                true,
                true,
                Some(false),
                &["--ignore-gpu-blocklist"][..],
            ),
            (
                Hardware,
                true,
                true,
                Some(true),
                &[
                    "--ignore-gpu-blocklist",
                    "--use-gl=angle",
                    "--use-angle=gl-egl",
                ][..],
            ),
        ] {
            let options = BrowserLaunchOptions {
                gpu,
                ..BrowserLaunchOptions::headless(headless)
            };
            let args = options.chrome_args_for_platform(is_linux, || {
                usable_render_node.expect("must not probe DRM outside Linux headless Hardware mode")
            });
            let expected: Vec<_> = MANDATORY_CHROME_ARGS
                .iter()
                .chain(expected)
                .map(OsString::from)
                .collect();
            assert_eq!(
                args, expected,
                "{gpu:?}, headless={headless}, linux={is_linux}, DRM availability={usable_render_node:?}"
            );
            if is_linux == cfg!(target_os = "linux") && usable_render_node.is_none() {
                assert_eq!(options.chrome_args(), expected);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1, Chrome and a working Linux GPU"]
    fn hardware_launch_streams_frames_with_and_without_egl() {
        use std::sync::{mpsc, Arc};
        use headless_chrome::protocol::cdp::{types::Event, Page};

        assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
        let expect_fallback = std::env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES")
            .is_some_and(|path| path == "/dev/null");
        let profile = tempfile::tempdir().unwrap();
        let page = profile.path().join("animated.html");
        std::fs::write(
            &page,
            r#"<!doctype html><canvas width=800 height=480 style="width:400px;height:240px"></canvas>
<script>
const canvas = document.querySelector('canvas');
const gl = canvas.getContext('webgl');
const debug = gl?.getExtension('WEBGL_debug_renderer_info');
window.renderer = gl ? gl.getParameter(debug?.UNMASKED_RENDERER_WEBGL ?? gl.RENDERER) : 'unavailable';
const ctx = gl ? null : canvas.getContext('2d');
function draw(time) {
    const red = 0.5 + 0.5 * Math.sin(time / 100);
    if (gl) {
        gl.clearColor(red, 0.2, 0.4, 1);
        gl.clear(gl.COLOR_BUFFER_BIT);
    } else {
        ctx.fillStyle = `rgb(${Math.floor(red * 255)}, 51, 102)`;
        ctx.fillRect(0, 0, canvas.width, canvas.height);
    }
    requestAnimationFrame(draw);
}
requestAnimationFrame(draw);
</script>"#,
        )
        .unwrap();
        let started = Instant::now();
        let _deadline = CommandDeadlineGuard::new(started + Duration::from_secs(12));
        let runtime = crate::BrowserRuntime::launch(
            profile.path().join("chrome"),
            BrowserLaunchOptions {
                gpu: BrowserGpuMode::Hardware,
                extra_args: vec!["--force-device-scale-factor=2".to_string()],
                ..BrowserLaunchOptions::headless(true)
            },
        )
        .unwrap();
        let launch_ms = started.elapsed().as_millis();
        let tab = runtime.browser.new_tab().unwrap();
        tab.navigate_to(url::Url::from_file_path(page).unwrap().as_str())
            .unwrap()
            .wait_until_navigated()
            .unwrap();
        let renderer = tab
            .evaluate("window.renderer", false)
            .unwrap()
            .value
            .unwrap();
        let renderer = renderer.as_str().unwrap();
        let gpu = runtime.browser.call_method(GetGpuInfo {}).unwrap();
        let features = &gpu["gpu"]["featureStatus"];

        let (tx, rx) = mpsc::channel();
        let _listener = tab
            .add_event_listener(Arc::new(move |event: &Event| {
                if let Event::PageScreencastFrame(event) = event {
                    let _ = tx.send((event.params.session_id, event.params.data.len()));
                }
            }))
            .unwrap();
        tab.start_screencast(
            Some(Page::StartScreencastFormatOption::Jpeg),
            Some(70),
            Some(800),
            Some(480),
            None,
        )
        .unwrap();
        let capture_end = Instant::now() + Duration::from_secs(2);
        let mut frames = 0;
        while let Ok((id, bytes)) =
            rx.recv_timeout(capture_end.saturating_duration_since(Instant::now()))
        {
            assert!(bytes > 0, "empty screencast frame");
            tab.ack_screencast(id).unwrap();
            frames += 1;
            if Instant::now() >= capture_end {
                break;
            }
        }
        tab.stop_screencast().unwrap();
        eprintln!("launch_ms={launch_ms} renderer={renderer:?} frames/2s={frames} gpu={features}");
        assert!(
            frames > 1,
            "the animated page did not deliver multiple frames"
        );
        if expect_fallback {
            assert!(features["gpu_compositing"]
                .as_str()
                .is_some_and(|status| status != "enabled"));
        } else {
            assert_eq!(features["gpu_compositing"], "enabled");
            assert_ne!(renderer, "unavailable");
            assert!(!renderer.to_ascii_lowercase().contains("swiftshader"));
        }
    }
}
