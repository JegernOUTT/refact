#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::{sleep, timeout};

const PROFILE: &[u8] = b"alias ll='ls -l'\n# >>> Refact installer >>>\nexport PATH=\"$HOME/.refact/bin:$PATH\"\n# <<< Refact installer <<<\nprintf '%s\\n' ready\n";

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
    let config_contents = b"mdns:\n  enabled: false\nscheduler:\n  enabled: false\n";
    fs::write(&daemon_config, config_contents).unwrap();

    let mut daemon = command()
        .args(["daemon", "--foreground", "--port", "0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = daemon.id().unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    timeout(Duration::from_secs(15), async {
        loop {
            assert_eq!(
                daemon.try_wait().unwrap(),
                None,
                "fixture daemon exited early"
            );
            if let Ok(bytes) = fs::read(&daemon_json) {
                let info: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(info["pid"].as_u64(), Some(u64::from(pid)));
                let port = info["port"].as_u64().unwrap();
                if let Ok(response) = http
                    .get(format!("http://127.0.0.1:{port}/daemon/v1/status"))
                    .send()
                    .await
                {
                    if response.status().is_success() {
                        let status: serde_json::Value = response.json().await.unwrap();
                        assert_eq!(status["pid"].as_u64(), Some(u64::from(pid)));
                        break;
                    }
                }
            }
            sleep(Duration::from_millis(25)).await;
        }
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
