use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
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
    daemon_dir: PathBuf,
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
            daemon_dir: dirs.daemon_dir.clone(),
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

    /// Waits for the end of a daemon that was told to go.
    #[cfg(target_os = "linux")]
    pub async fn ended(mut self) {
        tokio::time::timeout(SHUTDOWN_OBSERVATION, self.child.wait())
            .await
            .expect("the daemon does not end")
            .expect("reap owned daemon");
    }

    pub async fn shutdown(mut self) {
        let _ = self
            .post_json("/daemon/v1/shutdown", json!({"reason": "test"}))
            .await;
        let requested = std::time::Instant::now();
        if let Ok(status) = tokio::time::timeout(SHUTDOWN_BUDGET, self.child.wait()).await {
            status.expect("reap owned daemon");
            return;
        }
        // Over budget, which fails the test. Snapshot the processes now, then keep waiting to
        // measure how long the shutdown really takes, and report where the time went.
        let processes = process_tree(self.child.id());
        let outcome = match tokio::time::timeout(SHUTDOWN_OBSERVATION, self.child.wait()).await {
            Ok(status) => format!(
                "the daemon exited {:.2} s after the shutdown request ({})",
                requested.elapsed().as_secs_f64(),
                status.map_or_else(
                    |error| format!("wait failed: {error}"),
                    |status| status.to_string()
                ),
            ),
            Err(_) => format!(
                "the daemon is still alive after {} s",
                (SHUTDOWN_BUDGET + SHUTDOWN_OBSERVATION).as_secs()
            ),
        };
        panic!(
            "owned daemon must finish graceful shutdown before restart within {} s: {outcome}\n\n\
             == daemon process tree when the {} s budget ran out ==\n{processes}{}",
            SHUTDOWN_BUDGET.as_secs(),
            SHUTDOWN_BUDGET.as_secs(),
            shutdown_logs(&self.daemon_dir),
        );
    }
}

/// How long the daemon may take from the shutdown request to its exit.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(10);
/// How much longer an over-budget shutdown is watched, to measure it, before the test fails.
const SHUTDOWN_OBSERVATION: Duration = Duration::from_secs(30);
/// How many trailing lines of each log the failure shows.
const SHUTDOWN_LOG_LINES: usize = 200;

/// The last lines of the daemon's log, of every project worker's log and of the daemon's events.
fn shutdown_logs(daemon_dir: &Path) -> String {
    let logs = daemon_dir.join("logs");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&logs)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.starts_with("daemon") || name.starts_with("project-worker-")
                        })
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files.push(daemon_dir.join("events.jsonl"));
    let mut out = String::new();
    for path in files {
        out.push_str(&format!(
            "\n== last {SHUTDOWN_LOG_LINES} lines of {} ==\n",
            path.display()
        ));
        match std::fs::read(&path) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let lines: Vec<&str> = text.lines().collect();
                for line in &lines[lines.len().saturating_sub(SHUTDOWN_LOG_LINES)..] {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            Err(error) => out.push_str(&format!("({error})\n")),
        }
    }
    out
}

/// The daemon and its descendants: from `/proc` (state, wait channel, command line and threads
/// grouped by name, state and wait channel), or from `ps` where there is no `/proc`.
fn process_tree(root: Option<u32>) -> String {
    let Some(root) = root else {
        return "(the daemon was already reaped)\n".into();
    };
    if Path::new("/proc/self/stat").exists() {
        if let Some(tree) = proc_process_tree(root) {
            return tree;
        }
    }
    ps_process_tree(root)
}

/// State and parent of a process or thread from its `stat` file.
fn proc_stat(path: &Path) -> Option<(String, String, u32)> {
    let stat = std::fs::read_to_string(path).ok()?;
    let (head, rest) = stat.rsplit_once(')')?;
    let name = head.split_once('(')?.1.to_owned();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.to_owned();
    let parent = fields.next()?.parse().ok()?;
    Some((name, state, parent))
}

fn proc_process_tree(root: u32) -> Option<String> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some((_, _, parent)) = proc_stat(&entry.path().join("stat")) {
            children.entry(parent).or_default().push(pid);
        }
    }
    let mut out = String::new();
    let mut stack = vec![(root, 0)];
    while let Some((pid, depth)) = stack.pop() {
        let dir = PathBuf::from(format!("/proc/{pid}"));
        let indent = "  ".repeat(depth);
        let Some((name, state, parent)) = proc_stat(&dir.join("stat")) else {
            out.push_str(&format!("{indent}pid {pid}: gone\n"));
            continue;
        };
        let wchan = std::fs::read_to_string(dir.join("wchan")).unwrap_or_default();
        let cmdline = std::fs::read(dir.join("cmdline"))
            .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
            .unwrap_or_default();
        out.push_str(&format!(
            "{indent}pid {pid} (parent {parent}) {name} state {state} wchan {wchan}: {}\n",
            cmdline.trim().chars().take(300).collect::<String>()
        ));
        let mut threads: BTreeMap<(String, String, String), usize> = BTreeMap::new();
        for task in std::fs::read_dir(dir.join("task"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Some((name, state, _)) = proc_stat(&task.path().join("stat")) {
                let wchan = std::fs::read_to_string(task.path().join("wchan")).unwrap_or_default();
                *threads.entry((name, state, wchan)).or_default() += 1;
            }
        }
        for ((name, state, wchan), count) in threads {
            out.push_str(&format!(
                "{indent}  {count} thread(s) {name} state {state} wchan {wchan}\n"
            ));
        }
        let mut kids = children.remove(&pid).unwrap_or_default();
        kids.sort_unstable_by(|a, b| b.cmp(a));
        stack.extend(kids.into_iter().map(|kid| (kid, depth + 1)));
    }
    Some(out)
}

fn ps_process_tree(root: u32) -> String {
    let output = match std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat=,etime=,command="])
        .output()
    {
        Ok(output) => String::from_utf8_lossy(&output.stdout).into_owned(),
        Err(error) => return format!("(ps failed: {error})\n"),
    };
    let rows: Vec<(u32, u32, &str)> = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let parent = fields.next()?.parse().ok()?;
            Some((pid, parent, line.trim()))
        })
        .collect();
    let mut out = String::new();
    let mut stack = vec![(root, 0)];
    while let Some((pid, depth)) = stack.pop() {
        match rows.iter().find(|(row, _, _)| *row == pid) {
            Some((_, _, line)) => out.push_str(&format!("{}{line}\n", "  ".repeat(depth))),
            None => out.push_str(&format!("{}pid {pid}: gone\n", "  ".repeat(depth))),
        }
        stack.extend(
            rows.iter()
                .filter(|(_, parent, _)| *parent == pid)
                .map(|(kid, _, _)| (*kid, depth + 1)),
        );
    }
    out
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
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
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
    let name = path
        .file_name()
        .expect("watched file has a name")
        .to_owned();
    let (changed, changes) = tokio::sync::watch::channel(0u64);
    let mut watch = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let event = event.expect("test filesystem watcher error");
        if !matches!(event.kind, EventKind::Access(_))
            && event
                .paths
                .iter()
                .any(|path| path.file_name() == Some(name.as_os_str()))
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
