use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use refact_runtime_api::event_bus::Identity;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

#[path = "../../support/event_bus.rs"]
mod event_bus;
pub use event_bus::TestBus;

pub const E2E_ENV: &str = "REFACT_DAEMON_E2E";

pub fn e2e_enabled() -> bool {
    std::env::var(E2E_ENV).ok().as_deref() == Some("1")
}

pub struct E2eDirs {
    _tmp: TempDir,
    pub daemon_dir: PathBuf,
    pub home_dir: PathBuf,
}

impl E2eDirs {
    pub fn new() -> Self {
        let tmp = tempdir().unwrap();
        let daemon_dir = tmp.path().join("daemon");
        let home_dir = tmp.path().join("home");
        std::fs::create_dir_all(&daemon_dir).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        Self {
            _tmp: tmp,
            daemon_dir,
            home_dir,
        }
    }

    pub fn write_daemon_config(&self, idle_timeout_secs: u64) {
        std::fs::write(
            self.daemon_dir.join("daemon.yaml"),
            format!("port: 0\nbind: 127.0.0.1\nidle_timeout_secs: {idle_timeout_secs}\nauth:\n  enabled: true\n"),
        )
        .unwrap();
    }
}

pub struct DaemonProcess {
    child: Child,
    base_url: String,
    token: String,
    client: reqwest::Client,
    pub bus: TestBus,
}

impl DaemonProcess {
    pub async fn start(dirs: &E2eDirs) -> Self {
        Self::start_with_extra_env(dirs, &[]).await
    }

    pub async fn start_with_extra_env(dirs: &E2eDirs, extra_env: &[(&str, &str)]) -> Self {
        let launch_nonce = uuid::Uuid::new_v4().to_string();
        let mut command = Command::new(refact_bin());
        // The installed CLI and its worker must run without the repository as cwd.
        command.current_dir(&dirs.home_dir);
        command
            .arg("daemon")
            .arg("--foreground")
            .env("REFACT_DAEMON_DIR", &dirs.daemon_dir)
            .env("REFACT_DAEMON_LAUNCH_NONCE", &launch_nonce)
            .env("HOME", &dirs.home_dir)
            .env("XDG_CACHE_HOME", dirs.home_dir.join(".cache"))
            .env("REFACT_DISABLE_SCHEDULER", "0")
            .env("NO_COLOR", "1")
            // Poll idle workers sub-second so idle-stop is detected quickly and
            // deterministically instead of on the coarse 60s production cadence.
            // Tests using long idle_timeout_secs never idle-stop regardless.
            .env("REFACT_DAEMON_IDLE_TICK_MS", "500")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let path = dirs.daemon_dir.join("daemon.json");
        let (_watch, mut changes) = watch_file(&path);
        let mut child = command.spawn().unwrap();
        let info = tokio::select! {
            result = child.wait() => panic!("daemon exited before discovery: {result:?}"),
            info = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    if let Some(info) = read_json_file(&path).await {
                        if info["launch_nonce"] == launch_nonce {
                            break info;
                        }
                    }
                    changes.changed().await.expect("discovery watcher closed");
                }
            }) => info.expect("timed out waiting for owned daemon discovery"),
        };
        assert_eq!(info["pid"].as_u64(), child.id().map(u64::from));
        let base_url = format!("http://127.0.0.1:{}", info["port"].as_u64().unwrap());
        let token = info["auth_token"].as_str().unwrap().to_owned();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let bus = TestBus::connect(&client, format!("{base_url}/daemon/v1/event-bus"), &token)
            .await
            .expect("authenticated daemon hello");
        assert!(matches!(&bus.hello.identity, Identity::Daemon {
            instance_id, launch_nonce: Some(actual), project_id: None,
        } if !instance_id.is_empty() && actual == &launch_nonce));
        Self {
            child,
            base_url,
            token,
            client,
            bus,
        }
    }

    pub async fn post_json(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    pub async fn get(&self, path: &str) -> reqwest::Response {
        self.client
            .get(format!("{}{path}", self.base_url))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }

    pub async fn project_bus(&self, project_id: &str) -> TestBus {
        let project_client = reqwest::Client::builder().no_proxy().build().unwrap();
        let bus = TestBus::connect(
            &project_client,
            format!("{}/p/{project_id}/v1/event-bus", self.base_url),
            &self.token,
        )
        .await
        .expect("authenticated project hello");
        assert!(matches!(
            (&self.bus.hello.identity, &bus.hello.identity),
            (Identity::Daemon { instance_id: global_id, .. }, Identity::Daemon {
                instance_id, project_id: Some(actual), ..
            }) if instance_id == global_id && actual == project_id
        ));
        bus
    }

    pub async fn shutdown(mut self) {
        let _ = self
            .post_json("/daemon/v1/shutdown", json!({"reason": "test"}))
            .await;
        tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("owned daemon must finish graceful shutdown before restart")
            .expect("reap owned daemon");
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

pub fn refact_bin() -> PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_refact") {
        return PathBuf::from(path);
    }
    if let Some(path) = option_env!("CARGO_BIN_EXE_refact") {
        return PathBuf::from(path);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        .join("target")
        .join("debug")
        .join(if cfg!(windows) {
            "refact.exe"
        } else {
            "refact"
        })
}

pub fn watch_file(
    path: &std::path::Path,
) -> (
    notify::RecommendedWatcher,
    tokio::sync::watch::Receiver<u64>,
) {
    use notify::{EventKind, RecursiveMode, Watcher};
    // The watch is non-recursive on the file's directory, so every event names that directory or
    // one of its entries. Compare entry names: FSEvents (macOS) reports canonical paths
    // (`/private/var/...` for a temporary directory under `/var/...`), never the spelling given.
    let name = path.file_name().expect("watched file has a name").to_owned();
    let (changed, changes) = tokio::sync::watch::channel(0u64);
    let mut watch = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let event = event.expect("test filesystem watcher error");
        if !matches!(event.kind, EventKind::Access(_))
            && event.paths.iter().any(|path| path.file_name() == Some(name.as_os_str()))
        {
            changed.send_modify(|revision| *revision += 1);
        }
    })
    .expect("create test filesystem watcher");
    watch
        .watch(path.parent().unwrap(), RecursiveMode::NonRecursive)
        .expect("watch test file's directory across atomic replacements");
    (watch, changes)
}

pub async fn read_json_file(path: &std::path::Path) -> Option<Value> {
    serde_json::from_slice(&tokio::fs::read(path).await.ok()?).ok()
}

pub fn make_project(name: &str) -> TempDir {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("README.md"), format!("# {name}\n")).unwrap();
    let _ = std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .current_dir(dir.path())
        .status();
    dir
}

pub async fn lsp_initialize(port: u64, id: u64) -> Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port as u16))
        .await
        .unwrap();
    write_lsp_message(
        &mut stream,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "processId": null,
                "rootUri": null,
                "capabilities": {},
                "workspaceFolders": null
            }
        }),
    )
    .await;
    read_lsp_response(&mut stream, id).await
}

async fn write_lsp_message(stream: &mut TcpStream, value: Value) {
    let body = value.to_string();
    let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
    stream.write_all(frame.as_bytes()).await.unwrap();
}

async fn read_lsp_response(stream: &mut TcpStream, id: u64) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let message = read_lsp_message(stream).await;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
        }
    })
    .await
    .unwrap()
}

async fn read_lsp_message(stream: &mut TcpStream) -> Value {
    let mut header = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        stream.read_exact(&mut byte).await.unwrap();
        header.push(byte[0]);
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let header = String::from_utf8(header).unwrap();
    let content_length = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap();
    let mut body = vec![0_u8; content_length];
    stream.read_exact(&mut body).await.unwrap();
    serde_json::from_slice::<Value>(&body).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn daemon_dir_env_redirects_runtime_paths() {
        let temp = tempdir().unwrap();
        let previous = std::env::var_os(refact_app::daemon::paths::DAEMON_DIR_ENV);
        std::env::set_var(refact_app::daemon::paths::DAEMON_DIR_ENV, temp.path());

        assert_eq!(refact_app::daemon::paths::daemon_dir(), temp.path());
        assert_eq!(
            refact_app::daemon::paths::daemon_config_path(),
            temp.path().join("daemon.yaml")
        );
        assert_eq!(
            refact_app::daemon::paths::daemon_json_path(),
            temp.path().join("daemon.json")
        );

        match previous {
            Some(value) => std::env::set_var(refact_app::daemon::paths::DAEMON_DIR_ENV, value),
            None => std::env::remove_var(refact_app::daemon::paths::DAEMON_DIR_ENV),
        }
    }
}
