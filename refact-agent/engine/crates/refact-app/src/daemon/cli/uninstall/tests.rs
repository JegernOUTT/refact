use std::os::unix::fs::symlink;
use std::process::{Child, Command};

use super::*;

const POSIX_BLOCK: &[u8] = b"# >>> Refact installer >>>\nexport PATH=\"$HOME/.refact/bin:$PATH\"\n# <<< Refact installer <<<\n";
const FISH_BLOCK: &[u8] = b"# >>> Refact installer >>>\nfish_add_path \"$HOME/.refact/bin\"\n# <<< Refact installer <<<\n";

fn private_dirs(path: &Path) {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)
        .unwrap();
}

fn fixture() -> (tempfile::TempDir, Install) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let binary = home.join(INSTALL_BIN);
    private_dirs(binary.parent().unwrap());
    fs::write(&binary, b"fixture executable bytes").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let metadata = fs::metadata(binary).unwrap();
    let setup = Install {
        home,
        xdg: None,
        uid: metadata.uid(),
        running: identity(&metadata),
    };
    (root, setup)
}

fn write(home: &Path, relative: &str, content: &[u8]) -> PathBuf {
    let path = home.join(relative);
    private_dirs(path.parent().unwrap());
    fs::write(&path, content).unwrap();
    path
}

#[test]
fn removal_is_exact_and_preserves_bytes_around_the_block() {
    let head = b"before\xff\r\n\n";
    let tail = b"after\r\nno trailing newline";
    let bytes = [head.as_slice(), POSIX_BLOCK, tail].concat();
    assert_eq!(
        remove_block(&bytes, POSIX_PATH).unwrap(),
        Some([head.as_slice(), tail].concat())
    );
    assert_eq!(
        remove_block(FISH_BLOCK, FISH_PATH).unwrap(),
        Some(Vec::new())
    );
    assert_eq!(remove_block(POSIX_PATH, POSIX_PATH).unwrap(), None);
    for malformed in [
        [POSIX_BLOCK, POSIX_BLOCK].concat(),
        [POSIX_BLOCK, b"   # >>> Refact installer >>>\n"].concat(),
        [BEGIN, b"\n", POSIX_PATH, b"\n# added\n", END, b"\n"].concat(),
        [END, b"\n", POSIX_PATH, b"\n", BEGIN, b"\n"].concat(),
        POSIX_BLOCK[..POSIX_BLOCK.len() - 1].to_vec(),
        FISH_BLOCK.to_vec(),
    ] {
        assert!(remove_block(&malformed, POSIX_PATH).is_err());
    }
}

#[test]
fn ambiguous_profiles_and_noninstaller_links_are_reported_and_kept() {
    let (root, mut setup) = fixture();
    let home = &setup.home;
    let binary = home.join(INSTALL_BIN);
    let valid = write(
        home,
        ".bashrc",
        &[b"user content\r\n".as_slice(), POSIX_BLOCK].concat(),
    );
    fs::set_permissions(&valid, fs::Permissions::from_mode(0o600)).unwrap();
    let external = write(root.path(), "shared", POSIX_BLOCK);
    symlink(&external, home.join(".zshrc")).unwrap();
    fs::hard_link(&external, home.join(".profile")).unwrap();
    setup.xdg = Some(root.path().join("other-config"));
    let fish = write(setup.xdg.as_ref().unwrap(), "fish/config.fish", FISH_BLOCK);
    let aliased_dir = root.path().join("aliased-config");
    private_dirs(&aliased_dir.join("fish"));
    let fish_outside = write(&aliased_dir, "fish/config.fish", FISH_BLOCK);
    symlink(&aliased_dir, home.join(".config")).unwrap();
    private_dirs(&home.join("bin"));
    private_dirs(&home.join(".local/bin"));
    let kept_symlink = home.join("bin/refact");
    symlink("../.refact/bin/refact", &kept_symlink).unwrap();
    let owned = home.join(".local/bin/refact");
    symlink(&binary, &owned).unwrap();
    let plan = setup.plan().unwrap();
    let mut out = Vec::new();
    plan.report(None, true, &mut out).unwrap();
    let result: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(result["links"], json!([owned]));
    assert_eq!(result["profiles"], json!([valid, fish]));
    assert_eq!(result["warnings"].as_array().unwrap().len(), 4);
    for path in [
        kept_symlink.as_path(),
        &home.join(".zshrc"),
        &home.join(".profile"),
        &home.join(".config/fish/config.fish"),
    ] {
        assert!(result["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["path"] == path.to_str().unwrap()));
    }
    setup.apply_checked(&plan, || Ok(())).unwrap();
    assert!(!binary.exists());
    assert!(fs::symlink_metadata(owned).is_err());
    assert_eq!(
        fs::read_link(&kept_symlink).unwrap(),
        Path::new("../.refact/bin/refact")
    );
    assert_eq!(fs::read(valid.clone()).unwrap(), b"user content\r\n");
    assert_eq!(fs::metadata(valid).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::read(fish).unwrap(), b"");
    assert_eq!(fs::read_link(home.join(".zshrc")).unwrap(), external);
    assert_eq!(fs::read(home.join(".profile")).unwrap(), POSIX_BLOCK);
    assert_eq!(fs::read(fish_outside).unwrap(), FISH_BLOCK);
}

#[test]
fn replacement_binary_or_profile_refuses_all_mutations() {
    let (_root, setup) = fixture();
    let profile = write(&setup.home, ".bashrc", POSIX_BLOCK);
    let binary = setup.home.join(INSTALL_BIN);
    let plan = setup.plan().unwrap();
    fs::write(&profile, [b"new\n".as_slice(), POSIX_BLOCK].concat()).unwrap();
    assert!(setup
        .apply_checked(&plan, || Ok(()))
        .unwrap_err()
        .message
        .contains("plan changed"));
    assert_eq!(
        fs::read(&profile).unwrap(),
        [b"new\n".as_slice(), POSIX_BLOCK].concat()
    );
    let hardlink = setup.home.join("duplicate");
    fs::hard_link(&binary, &hardlink).unwrap();
    assert!(setup
        .plan()
        .err()
        .unwrap()
        .message
        .contains("single-link executable"));
    fs::remove_file(hardlink).unwrap();
    fs::rename(&binary, setup.home.join("original")).unwrap();
    fs::write(&binary, b"replacement").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(setup
        .plan()
        .err()
        .unwrap()
        .message
        .contains("single-link executable"));
    assert_eq!(fs::read(binary).unwrap(), b"replacement");
}

struct FixtureChild(Child);

impl Drop for FixtureChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn apply_holds_the_first_daemon_lease_until_cleanup_finishes() {
    let (_root, setup) = fixture();
    let binary = setup.home.join(INSTALL_BIN);
    let daemon_dir = setup.home.join(".cache/refact/daemon");
    assert!(!daemon_dir.exists());
    let (stopped, fence) = stop_install_daemon(&daemon_dir, &binary, setup.running, setup.uid)
        .await
        .unwrap();
    assert!(!stopped);
    let mut startup = crate::daemon::lock::open_lock(&daemon_dir.join("daemon.lock")).unwrap();
    assert!(matches!(
        crate::daemon::lock::try_lock(&mut startup),
        Err(error) if crate::daemon::lock::is_already_locked(&error)
    ));
    let plan = setup.plan().unwrap();
    setup
        .apply_checked(&plan, || {
            fence
                .recheck(&daemon_dir, setup.uid)
                .map_err(|e| shutdown_error(&e))
        })
        .unwrap();
    drop(fence);
    assert!(crate::daemon::lock::try_lock(&mut startup).is_ok());
    assert_eq!(fs::read(daemon_dir.join("daemon.lock")).unwrap(), b"");
    assert!(!daemon_dir.join("daemon.json").exists());
}

#[tokio::test]
async fn dropping_the_fence_releases_the_lease_while_a_duplicate_descriptor_is_open() {
    let (_root, setup) = fixture();
    let binary = setup.home.join(INSTALL_BIN);
    let daemon_dir = setup.home.join(".cache/refact/daemon");
    let (stopped, fence) = stop_install_daemon(&daemon_dir, &binary, setup.running, setup.uid)
        .await
        .unwrap();
    assert!(!stopped);
    // What a child that another thread forks holds until its exec closes the descriptor.
    let inherited = fence.lock.try_clone().unwrap();
    let mut startup = crate::daemon::lock::open_lock(&daemon_dir.join("daemon.lock")).unwrap();
    assert!(matches!(
        crate::daemon::lock::try_lock(&mut startup),
        Err(error) if crate::daemon::lock::is_already_locked(&error)
    ));
    drop(fence);
    assert!(crate::daemon::lock::try_lock(&mut startup).is_ok());
    drop(inherited);
}

#[tokio::test]
async fn active_daemon_from_another_binary_is_refused_before_contact() {
    let (_root, setup) = fixture();
    let binary = setup.home.join(INSTALL_BIN);
    let daemon_dir = setup.home.join(".cache/refact/daemon");
    let lock_path = write(&daemon_dir, "daemon.lock", b"");
    let lock = File::open(&lock_path).unwrap();
    lock.try_lock().unwrap();
    let child = FixtureChild(Command::new("/bin/sleep").arg("60").spawn().unwrap());
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = json!({
        "pid": child.0.id(), "port": port, "bind": "127.0.0.1", "version": "fixture",
        "started_at_ms": 1, "hostname_local": "fixture", "urls": {"loopback": "", "mdns": ""},
    });
    let daemon_info = write(&daemon_dir, "daemon.json", state.to_string().as_bytes());
    let error = stop_install_daemon(&daemon_dir, &binary, setup.running, setup.uid)
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .contains("was not started from this installation binary"),
        "{}",
        error.message
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read(binary).unwrap(), b"fixture executable bytes");
    assert_eq!(fs::read(daemon_info).unwrap(), state.to_string().as_bytes());
    assert_eq!(fs::read(lock_path).unwrap(), b"");
}
