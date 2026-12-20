use std::env;
use std::io::{self, Write};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use cua_driver_contract::{
    ActionDeliveryMode, ActionResult, ActionRoute, ActionTarget, ClickInput, ClickPosition,
    GetWindowStateInput, InputDeliveryMode, ListWindowsInput, TypeTextInput, WindowStateOutput,
};
use cua_driver_sdk::{
    ConfiguredDriverOptions, CuaDriver, CuaDriverSession, DriverExecutionMode, DriverHostOptions,
    TrustedSessionOptions, RuntimeAuthorizationOptions, SessionPermissionMode,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::{sleep, timeout, Instant};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const TEXT: &str = "refact-cua-ok";
const TITLE: &str = "Refact isolated fixture";
/// The fixture's own worker switch; `--desktop-worker` is the production role in
/// `crate::desktop_worker`.
const SPIKE_WORKER_ARG: &str = "--desktop-spike-worker";

pub fn dispatch() {
    let Some(role) = env::args_os().nth(1) else {
        return;
    };
    if role != SPIKE_WORKER_ARG && role != "--desktop-spike" {
        return;
    }
    if env::args_os().count() != 2 || env::var("REFACT_CUA_TEST").as_deref() != Ok("isolated") {
        eprintln!("Only for the isolated desktop fixture");
        std::process::exit(2);
    }
    let result = if role == SPIKE_WORKER_ARG {
        worker()
    } else {
        crate::install_runtimes();
        refact_lsp::runtime_config::build_tokio_runtime().block_on(parent())
    };
    match result {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("Desktop fixture: {e}");
            std::process::exit(1);
        }
    }
}

fn send(event: Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{event}")?;
    out.flush()
}

fn isolated() -> Result<()> {
    if std::fs::read_to_string("/run/refact-cua-fixture")?.trim() != "private-xvfb"
        || env::var("DISPLAY")? != ":97"
        || std::path::Path::new("/dev/uinput").exists()
        || env::var_os("CUA_WAYLAND_NEST").is_some()
        || env::var_os("WAYLAND_DISPLAY").is_some()
    {
        return Err("not the private Xvfb fixture".into());
    }
    for key in [
        "XAUTHORITY",
        "AT_SPI_BUS_ADDRESS",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        if env::var(key)?.is_empty() {
            return Err(format!("missing {key}").into());
        }
    }
    Ok(())
}

fn verify_fixture(pid: u32, owner: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let image = |path: &str| -> io::Result<(u64, u64)> {
        let m = std::fs::metadata(path)?;
        Ok((m.dev(), m.ino()))
    };
    if image(&format!("/proc/{owner}/exe"))? != image("/proc/self/exe")? {
        return Err("parent is not the running Refact image".into());
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let parent = status
        .lines()
        .find_map(|s| s.strip_prefix("PPid:"))
        .ok_or("missing parent")?
        .trim()
        .parse::<u32>()?;
    if parent != owner || owner != std::os::unix::process::parent_id() {
        return Err(format!("fixture parent changed: {parent} != {owner}").into());
    }
    if image(&format!("/proc/{pid}/exe"))? != image("/usr/bin/zenity")? {
        return Err("wrong fixture executable".into());
    }
    Ok(())
}

fn guard_input(pid: u32, owner: u32, xid: u64) -> Result<()> {
    verify_fixture(pid, owner)?;
    if !platform_linux::x11::window_belongs_to_pid(xid, pid) {
        return Err("stale fixture handle".into());
    }
    Ok(())
}

fn worker() -> Result<()> {
    if let Err(error) = platform_linux::preflight() {
        send(json!({"event":"unavailable", "reason":error.to_string()}))?;
        return Ok(());
    }
    isolated()?;
    platform_linux::atspi::ensure_listener_active().map_err(|e| e.to_string())?;
    send(json!({"event":"ready"}))?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let pid: u32 = input.trim().parse()?;
    let owner = std::os::unix::process::parent_id();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !platform_linux::x11::list_windows(Some(pid))
        .iter()
        .any(|w| w.pid == Some(pid) && w.is_on_screen && w.title == TITLE)
    {
        if std::time::Instant::now() >= until {
            return Err("fixture never mapped".into());
        }
        std::thread::sleep(Duration::from_millis(35));
    }
    verify_fixture(pid, owner)?;
    let mut manifest = tempfile::NamedTempFile::new()?;
    write!(manifest, "version: 1\nmode: bounded\nexpires_after: 2m\nidle_timeout: 1m\nresources:\n  desktop:\n    applications: [{pid}]\n    display: false\nallow:\n  tools: [list_windows, get_window_state]\n")?;
    manifest.flush()?;
    let options = ConfiguredDriverOptions {
        claude_code_compatibility: false,
        authorization: RuntimeAuthorizationOptions {
            allowed_modes: vec![SessionPermissionMode::Bounded],
            compatibility_mode: SessionPermissionMode::Bounded,
            compatibility_capability_manifest_path: Some(
                manifest.path().to_str().ok_or("manifest path")?.to_string(),
            ),
            compatibility_bounded_manifest_path: None,
            unrestricted_acknowledged: false,
            max_session_ttl_seconds: 120,
            max_idle_ttl_seconds: 60,
        },
    };
    let host = DriverHostOptions {
        cursor: cursor_overlay::CursorConfig {
            enabled: false,
            ..Default::default()
        },
        host_owns_permission_ux: true,
        host_bundle_id: None,
        claude_code_compatibility: false,
        prepare_desktop_environment: false,
        register_host_tools: None,
        authorization_host: None,
        activity_observer: None,
    };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?
        .block_on(async {
            let driver = CuaDriver::try_create_configured_for_host(options, host)?;
            if driver.execution_mode() != DriverExecutionMode::Embedded {
                return Err("not embedded".into());
            }
            let result = exercise(&driver, pid, owner).await;
            driver.shutdown().await?;
            result
        })
}

async fn observe(
    driver: &CuaDriverSession,
    pid: u32,
    window_id: u64,
    image: bool,
) -> Result<WindowStateOutput> {
    let input: GetWindowStateInput = serde_json::from_value(json!({
        "pid": pid, "window_id":window_id, "include_accessibility_tree":true,
        "include_screenshot":image, "max_elements":30, "max_depth":12, "max_image_dimension":512
    }))?;
    let state = driver.get_window_state(input).await?;
    if state.window_id != window_id
        || state.pid != pid
        || state.window_title.as_deref() != Some(TITLE)
    {
        return Err("fixture identity changed".into());
    }
    Ok(state)
}

fn background(action: &ActionResult) -> Result<()> {
    if action.route != ActionRoute::Accessibility
        || action.delivery.as_ref().map(|d| d.mode) != Some(ActionDeliveryMode::Background)
    {
        return Err(format!("expected background accessibility, got {action:?}").into());
    }
    Ok(())
}

async fn exercise(driver: &CuaDriver, pid: u32, owner: u32) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(12);
    let window_id = loop {
        let list = driver
            .list_windows(ListWindowsInput {
                pid: Some(pid),
                on_screen_only: Some(true),
            })
            .await?;
        if let Some(w) = list
            .windows
            .iter()
            .find(|w| w.pid == Some(pid) && w.title == TITLE)
        {
            break w.window_id;
        }
        if Instant::now() >= deadline {
            return Err("no tokenized fixture".into());
        }
        sleep(Duration::from_millis(80)).await;
    };
    guard_input(pid, owner, window_id)?;
    let negative = driver.get_window_state(serde_json::from_value(json!({
        "pid":pid, "window_id":window_id, "include_screenshot":false, "include_accessibility_tree":true,
    }))?).await;
    match negative {
        Err(e) if e.to_string().contains("outside the capability manifest") => {}
        other => {
            return Err(format!("PID alone must not grant window access: {:?}", other.err()).into())
        }
    }
    let mut grant = tempfile::NamedTempFile::new()?;
    write!(grant, "version: 1\nmode: bounded\nexpires_after: 2m\nidle_timeout: 1m\nresources:\n  desktop:\n    windows:\n      - pid: {pid}\n        window_id: {window_id}\n    display: false\nallow:\n  tools: [get_window_state, type_text, click]\n")?;
    grant.flush()?;
    let driver = driver.create_trusted_session(TrustedSessionOptions {
        public_session: "refact-fixture".into(),
        mode: SessionPermissionMode::Bounded,
        ttl_seconds: 90,
        idle_ttl_seconds: 45,
        capability_manifest_path: Some(grant.path().to_str().ok_or("manifest path")?.into()),
        bounded_manifest_path: None,
    })?;
    let other = driver.get_window_state(serde_json::from_value(json!({
        "pid":pid, "window_id":window_id+1, "include_screenshot":false, "include_accessibility_tree":true,
    }))?).await;
    match other {
        Err(e) if e.to_string().contains("outside the capability manifest") => {}
        result => {
            return Err(format!(
                "wrong window not denied by the manifest: {:?}",
                result.err()
            )
            .into())
        }
    }
    let state = loop {
        let snapshot = observe(&driver, pid, window_id, true).await?;
        if snapshot
            .elements
            .iter()
            .flatten()
            .any(|e| e.label.as_deref() == Some("Approve") && e.element_token.is_some())
        {
            break snapshot;
        }
        if Instant::now() >= deadline {
            return Err("no tokenized button".into());
        }
        sleep(Duration::from_millis(80)).await;
    };
    let mut entries = state.elements.iter().flatten().filter(|e| e.role == "text");
    let entry = entries.next().ok_or("no entry")?;
    if entries.next().is_some()
        || entry.label.as_deref() != Some("Name")
        || entry.frame.is_none()
        || !entry.value.as_deref().unwrap_or_default().is_empty()
    {
        return Err("expected a single empty Name field".into());
    }
    let shot = state.images.first().ok_or("no screenshot")?;
    send(
        json!({"event":"observed", "pid_only_denied":true,"other_window_denied":true,"entry":entry.element_index, "pid":pid, "window":window_id, "snapshot":state.snapshot_id,
        "width":state.screenshot_width,"height":state.screenshot_height,"png":shot.data_base64,
        "labels":state.elements.iter().flatten().map(|e|e.label.clone()).collect::<Vec<_>>()}),
    )?;
    let target = ActionTarget::Window {
        pid,
        window_id,
    };
    guard_input(pid, owner, window_id)?;
    let typed = driver
        .type_text(TypeTextInput {
            text: TEXT.into(),
            target: Some(target.clone()),
            scope: None,
            session: None,
        })
        .await?;
    if typed.is_error {
        return Err(format!("typing refused: {}", typed.text).into());
    }
    let typing = typed.action.ok_or("missing typing delivery")?;
    background(&typing)?;
    let after = observe(&driver, pid, window_id, false).await?;
    let mut controls = after.elements.iter().flatten();
    let mut readbacks = controls.clone().filter(|e| e.role == "text");
    let field = readbacks.next().ok_or("lost entry")?;
    if readbacks.next().is_some()
        || entry.element_index != field.element_index
        || entry.frame != field.frame
        || field.value.as_deref() != Some(TEXT)
        || after.snapshot_id == state.snapshot_id
    {
        return Err(format!("field readback mismatch: {entry:?} -> {field:?}").into());
    }
    let mut matches = controls
        .by_ref()
        .filter(|e| e.role == "push button" && e.label.as_deref() == Some("Approve"));
    let token = matches
        .next()
        .and_then(|e| e.element_token.clone())
        .ok_or("no token")?;
    if matches.next().is_some() {
        return Err("ambiguous button".into());
    }
    send(
        json!({"event":"readback","value":field.value,"entry":field.element_index,"label":field.label,"snapshot":after.snapshot_id,"route":typing.route,"effect":typing.effect}),
    )?;
    let mut request = String::new();
    io::stdin().read_line(&mut request)?;
    if !matches!(request.as_str(), "click\n" | "hold\n") {
        return Err("invalid click request".into());
    }
    guard_input(pid, owner, window_id)?;
    let clicked = driver
        .click(ClickInput {
            target,
            position: ClickPosition::Element {
                element_token: token,
            },
            delivery_mode: InputDeliveryMode::Background,
            session: None,
            button: None,
            count: None,
        })
        .await?;
    background(&clicked)?;
    if request == "hold\n" {
        // Fault injection: the application can commit, but the caller gets no reply.
        io::stdin().read_line(&mut String::new())?;
        return Err("fault injection barrier unexpectedly released".into());
    }
    send(json!({"event":"click_reply", "route":clicked.route,"effect":clicked.effect}))?;
    Ok(())
}

async fn parent() -> Result<()> {
    let engine = refact_server::run_foreground_workspace();
    tokio::pin!(engine);
    tokio::select! {
        result = &mut engine => return Err(format!("engine stopped before probe completion: {result:?}").into()),
        probe = timeout(Duration::from_secs(55), control()) => probe??,
    }
    send(json!({"event":"probe_finished"}))?;
    engine.await?;
    Ok(())
}

async fn control() -> Result<()> {
    let mut requests = BufReader::new(tokio::io::stdin().take(256)).lines();
    let mut seen = std::collections::HashSet::new();
    while let Some(request) = requests.next_line().await? {
        let (key, op) = request.split_once(' ').ok_or("missing request ID")?;
        if key.is_empty() || !matches!(op, "click" | "hold" | "headless") {
            return Err("bad test command".into());
        }
        if !seen.insert(key.to_owned()) {
            send(json!({"event":"replay_refused", "id":key}))?;
            continue;
        }
        run_once(key, op, &mut requests).await?;
    }
    Ok(())
}

async fn run_once<R: tokio::io::AsyncBufRead + Unpin>(
    key: &str,
    op: &str,
    requests: &mut tokio::io::Lines<R>,
) -> Result<()> {
    let mut child = Command::new("/proc/self/exe");
    child
        .arg(SPIKE_WORKER_ARG)
        .env_clear()
        .env("REFACT_CUA_TEST", "isolated")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .env("DO_NOT_TRACK", "1");
    for key in [
        "PATH",
        "HOME",
        "LANG",
        "DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "AT_SPI_BUS_ADDRESS",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        if let Some(value) = env::var_os(key) {
            child.env(key, value);
        }
    }
    let mut worker = child
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    send(json!({"event":"worker", "pid":worker.id()}))?;
    let mut channel = worker.stdin.take().ok_or("missing worker stdin")?;
    let mut lines = BufReader::new(
        worker
            .stdout
            .take()
            .ok_or("missing worker stdout")?
            .take(2_000_000),
    )
    .lines();
    let start: Value = serde_json::from_str(&lines.next_line().await?.ok_or("missing preflight")?)?;
    if start["event"] == "unavailable" {
        send(start)?;
        if !worker.wait().await?.success() {
            return Err("failed worker preflight".into());
        }
        return Ok(());
    }
    if start["event"] != "ready" || op == "headless" {
        return Err("unexpected preflight".into());
    }
    isolated()?;
    let dialog = Command::new("/usr/bin/zenity")
        .args([
            "--entry",
            "--title",
            TITLE,
            "--text=Name",
            "--ok-label=Approve",
            "--cancel-label=Reject",
        ])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let pid = dialog.id().ok_or("missing dialog pid")?;
    channel.write_all(format!("{pid}\n").as_bytes()).await?;
    let mut obs: Value = serde_json::from_str(&lines.next_line().await?.ok_or("no observation")?)?;
    if obs["pid"] != pid || obs["event"] != "observed" {
        return Err("bad observation".into());
    }
    let image = base64::engine::general_purpose::STANDARD
        .decode(obs["png"].take().as_str().ok_or("image missing")?)?;
    if image.len() < 32
        || !image.starts_with(b"\x89PNG\r\n\x1a\n")
        || obs["width"] != u32::from_be_bytes(image[16..20].try_into()?)
        || obs["height"] != u32::from_be_bytes(image[20..24].try_into()?)
    {
        return Err("invalid PNG".into());
    }
    obs["png_bytes"] = json!(image.len());
    send(obs)?;
    let readback: Value = serde_json::from_str(&lines.next_line().await?.ok_or("no readback")?)?;
    if readback["event"] != "readback" || readback["value"] != TEXT {
        return Err("invalid readback".into());
    }
    send(readback)?;
    let permission = requests
        .next_line()
        .await?
        .ok_or("no fixture acknowledgement")?;
    if permission != format!("{key} proceed") {
        return Err("unexpected fixture acknowledgement".into());
    }
    channel.write_all(format!("{op}\n").as_bytes()).await?;
    send(json!({"event":"dispatched", "action":"click"}))?;
    let result = dialog.wait_with_output().await?;
    if !result.status.success() || result.stdout != format!("{TEXT}\n").as_bytes() {
        return Err("dialog did not commit exactly once".into());
    }
    send(json!({"event":"fixture_exit", "value":TEXT, "status":result.status.code()}))?;
    let reply = lines.next_line().await?;
    let status = worker.wait().await?;
    if let Some(line) = reply {
        let report: Value = serde_json::from_str(&line)?;
        if !status.success() || report["event"] != "click_reply" {
            return Err("invalid final reply".into());
        }
        send(report)?;
    } else {
        use std::os::unix::process::ExitStatusExt;
        send(json!({"event":"effect_unknown", "retry_safe":false, "signal":status.signal()}))?;
    }
    Ok(())
}
