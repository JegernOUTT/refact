#![cfg(target_os = "linux")]

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Stdio;
use std::time::Duration;

use refact_lsp::daemon::state::DaemonInfo;
use refact_runtime_api::event_bus::{Identity, Scope, Topic};
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, Command};
use tokio::time::{sleep, timeout};
use tokio_util::task::AbortOnDropHandle;

#[path = "support/event_bus.rs"]
mod event_bus;
use event_bus::TestBus;

const PROFILE: &[u8] = b"alias ll='ls -l'\n# >>> Refact installer >>>\nexport PATH=\"$HOME/.refact/bin:$PATH\"\n# <<< Refact installer <<<\nprintf '%s\\n' ready\n";

fn startup_error_class(line: &[u8]) -> Option<&'static str> {
    const PREFIXES: &[(&[u8], &str)] = &[
        (b"failed to load daemon config:", "config"),
        (b"failed to open daemon lock ", "lock_open"),
        (b"failed to lock daemon ", "lock_acquire"),
        (b"failed to bind daemon control API ", "listener_bind"),
        (
            b"failed to set daemon listener nonblocking:",
            "listener_setup",
        ),
        (
            b"failed to read daemon listener address:",
            "listener_address",
        ),
        (b"failed to create daemon server:", "server_setup"),
        (b"failed to encode daemon info:", "discovery_encode"),
        (b"failed to write daemon info:", "discovery_write"),
        (b"failed to build tokio runtime:", "tokio_runtime"),
        (
            b"failed to build supervisor event-bus client:",
            "supervisor_bus_client",
        ),
        (
            b"failed to build daemon supervisor http client:",
            "supervisor_http_client",
        ),
        (
            b"failed to build daemon proxy http client:",
            "proxy_http_client",
        ),
        (
            b"failed to build daemon proxy stream http client:",
            "proxy_stream_client",
        ),
    ];
    let discovery = b"/daemon.json:";
    if line.starts_with(b"failed to publish ")
        && line.windows(discovery.len()).any(|w| w == discovery)
    {
        return Some("discovery_publish");
    }
    PREFIXES
        .iter()
        .find_map(|&(prefix, class)| line.starts_with(prefix).then_some(class))
}

async fn drain_startup_stderr(mut stderr: ChildStderr) -> &'static str {
    let mut chunk = [0; 1024];
    let mut prefix = [0; 512];
    let mut len = 0;
    let mut class = "unclassified";
    loop {
        let count = match stderr.read(&mut chunk).await {
            Ok(0) => return startup_error_class(&prefix[..len]).unwrap_or(class),
            Ok(count) => count,
            Err(_) => return "stderr_read_error",
        };
        for &byte in &chunk[..count] {
            if byte == b'\n' {
                class = startup_error_class(&prefix[..len]).unwrap_or(class);
                len = 0;
            } else if len < prefix.len() {
                prefix[len] = byte;
                len += 1;
            }
        }
    }
}

#[tokio::test]
async fn uninstall_previews_refuses_unconfirmed_shutdown_then_stops_the_owned_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let binary = home.join(".refact/bin/refact");
    let link = home.join(".local/bin/refact");
    let profile = home.join(".bashrc");
    let daemon_dir = home.join(".cache/refact/daemon");
    let daemon_json = daemon_dir.join("daemon.json");
    for dir in [
        binary.parent().unwrap(),
        link.parent().unwrap(),
        &daemon_dir,
    ] {
        fs::create_dir_all(dir).unwrap();
        for ancestor in dir.ancestors().take_while(|path| *path != home) {
            fs::set_permissions(ancestor, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    fs::copy(env!("CARGO_BIN_EXE_refact"), &binary).unwrap();
    symlink(&binary, &link).unwrap();
    fs::write(&profile, PROFILE).unwrap();
    fs::write(&daemon_json, "broken daemon record").unwrap();

    let command = || {
        let mut command = Command::new(&link);
        command
            .current_dir(&home)
            .env_clear()
            .env("HOME", &home)
            .env("SHELL", "/bin/bash")
            .kill_on_drop(true);
        command
    };
    let run = |args: &'static [&'static str]| {
        let mut command = command();
        async move {
            timeout(Duration::from_secs(45), command.args(args).output())
                .await
                .expect("uninstall command did not finish")
                .unwrap()
        }
    };

    let preview = run(&["uninstall"]).await;
    assert!(preview.status.success(), "{preview:?}");
    assert!(String::from_utf8_lossy(&preview.stdout).contains("--apply"));
    assert!(binary.is_file());
    assert_eq!(fs::read_link(&link).unwrap(), binary);
    assert_eq!(fs::read(&profile).unwrap(), PROFILE);
    assert_eq!(
        fs::read_to_string(&daemon_json).unwrap(),
        "broken daemon record"
    );

    let refused = run(&["uninstall", "--apply"]).await;
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("daemon.json"),
        "{refused:?}"
    );
    assert!(binary.is_file());
    assert_eq!(fs::read_link(&link).unwrap(), binary);
    assert_eq!(fs::read(&profile).unwrap(), PROFILE);

    fs::remove_file(&daemon_json).unwrap();
    let project_data = home.join("project/.refact/keep");
    let config = home.join(".config/refact/keep");
    let cache = home.join(".cache/refact/keep");
    for path in [&project_data, &config, &cache] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"keep me").unwrap();
    }
    let daemon_config = home.join(".config/refact/daemon.yaml");
    let config_contents =
        b"mdns:\n  enabled: false\nscheduler:\n  enabled: false\nauth:\n  enabled: true\n";
    fs::write(&daemon_config, config_contents).unwrap();

    let launch_nonce = uuid::Uuid::new_v4().to_string();
    let mut daemon = command()
        .args(["daemon", "--foreground", "--port", "0"])
        .env("REFACT_DAEMON_LAUNCH_NONCE", &launch_nonce)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = daemon.id().unwrap();
    let mut startup_stderr = AbortOnDropHandle::new(tokio::spawn(drain_startup_stderr(
        daemon.stderr.take().unwrap(),
    )));
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .tls_certs_only([])
        .connect_timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    timeout(Duration::from_secs(15), async {
        let info: DaemonInfo = loop {
            if let Some(exit) = daemon.try_wait().unwrap() {
                let class = match timeout(Duration::from_secs(1), &mut startup_stderr).await {
                    Ok(Ok(class)) => class,
                    Ok(Err(_)) => "stderr_task_failed",
                    Err(_) => "stderr_drain_timeout",
                };
                panic!("fixture daemon exited early: {exit}; startup_error_class={class}");
            }
            match tokio::fs::read(&daemon_json).await {
                Ok(bytes) => {
                    break serde_json::from_slice(&bytes)
                        .unwrap_or_else(|_| panic!("invalid fixture daemon discovery record"));
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => panic!("cannot read fixture daemon discovery: {error}"),
            }
            sleep(Duration::from_millis(25)).await;
        };
        assert_eq!(info.pid, pid);
        assert!(
            info.launch_nonce.as_deref() == Some(launch_nonce.as_str()),
            "fixture discovery launch nonce mismatch"
        );
        assert!(
            info.bind == "127.0.0.1",
            "fixture bind is not IPv4 loopback"
        );
        assert_ne!(info.port, 0);
        let token = info
            .auth_token
            .as_deref()
            .filter(|token| !token.is_empty())
            .expect("fixture discovery did not publish an auth token");
        let url = format!("http://127.0.0.1:{}/daemon/v1/event-bus", info.port);
        let mut bus = TestBus::connect(&http, url, token)
            .await
            .unwrap_or_else(|_| panic!("cannot open authenticated fixture daemon event bus"));
        let Identity::Daemon {
            instance_id,
            launch_nonce: Some(nonce),
            project_id: None,
        } = &bus.hello.identity
        else {
            panic!("expected daemon-scoped event-bus hello with launch nonce");
        };
        assert!(!instance_id.is_empty());
        assert!(
            nonce == &launch_nonce,
            "fixture hello launch nonce mismatch"
        );
        let instance_id = instance_id.clone();

        bus.replace(&[(Topic::DaemonIdentity, Scope::Daemon)])
            .await
            .unwrap_or_else(|_| panic!("fixture daemon identity subscription failed"));
        let (topic, identity) = bus
            .next_snapshot()
            .await
            .unwrap_or_else(|_| panic!("cannot read fixture daemon identity snapshot"));
        assert_eq!(topic, Topic::DaemonIdentity);
        assert!(
            identity["kind"].as_str() == Some("daemon"),
            "not a daemon identity"
        );
        assert!(
            identity["instance_id"].as_str() == Some(instance_id.as_str()),
            "fixture snapshot instance differs from hello"
        );
        assert!(
            identity["launch_nonce"].as_str() == Some(launch_nonce.as_str()),
            "fixture snapshot launch nonce mismatch"
        );
        assert_eq!(identity["pid"].as_u64(), Some(u64::from(pid)));
        assert_eq!(identity["port"].as_u64(), Some(u64::from(info.port)));
        assert_eq!(identity["started_at_ms"].as_u64(), Some(info.started_at_ms));
        assert!(
            identity["version"].as_str() == Some(info.version.as_str()),
            "fixture snapshot version differs from discovery"
        );
        assert_eq!(
            daemon.try_wait().unwrap(),
            None,
            "fixture daemon exited during readiness"
        );
    })
    .await
    .expect("fixture daemon did not become ready");

    let lock = daemon_dir.join("daemon.lock");
    let lock_before = fs::read(&lock).unwrap();
    let applied = run(&["uninstall", "--apply", "--json"]).await;
    assert!(applied.status.success(), "{applied:?}");
    let result: serde_json::Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(result["applied"], true);
    assert_eq!(result["daemon_stopped"], true);
    let exit = timeout(Duration::from_secs(5), daemon.wait())
        .await
        .expect("fixture daemon did not exit")
        .unwrap();
    assert!(exit.success(), "{exit:?}");
    for path in [&binary, &link] {
        assert_eq!(
            fs::symlink_metadata(path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
        );
    }
    assert_eq!(
        fs::read(&profile).unwrap(),
        b"alias ll='ls -l'\nprintf '%s\\n' ready\n"
    );
    for path in [&project_data, &config, &cache] {
        assert_eq!(fs::read(path).unwrap(), b"keep me");
    }
    assert_eq!(fs::read(&daemon_config).unwrap(), config_contents);
    assert_eq!(fs::read(&lock).unwrap(), lock_before);
    assert_eq!(
        fs::symlink_metadata(&daemon_json).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}
