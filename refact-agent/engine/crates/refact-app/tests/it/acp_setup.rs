//! `refact acp setup` as a user runs it, in a home of their own.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use refact_lsp::host::lock;
use serde_json::{json, Value};

use crate::e2e_helpers::refact_bin;

struct User {
    home: tempfile::TempDir,
    /// The installed program, as `PATH` finds it.
    refact: PathBuf,
}

impl User {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let refact = bin.join("refact");
        std::os::unix::fs::symlink(refact_bin(), &refact).unwrap();
        Self {
            home,
            refact,
        }
    }

    fn config(&self) -> PathBuf {
        self.home.path().join(".jetbrains/acp.json")
    }

    fn setup(&self, args: &[&str]) -> Command {
        let mut command = Command::new(refact_bin());
        command
            .args(["acp", "setup", "--client", "jetbrains"])
            .args(args)
            .env("HOME", self.home.path())
            .env("REFACT_DAEMON_DIR", self.home.path().join("daemon"))
            .env("PATH", self.home.path().join("bin"))
            .stdin(Stdio::null());
        command
    }

    /// The exit code, the status, and the command it names.
    fn run(&self, args: &[&str]) -> (i32, String, Option<String>) {
        let args = [args, &["--json"]].concat();
        let done = self.setup(&args).output().unwrap();
        let answer: Value = serde_json::from_slice(&done.stdout)
            .unwrap_or_else(|error| panic!("{args:?}: {error}: {done:?}"));
        let status = if answer["ok"] == true {
            assert_eq!(answer["file"], json!(self.config()), "{answer}");
            &answer["status"]
        } else {
            &answer["kind"]
        };
        (
            done.status.code().unwrap(),
            status.as_str().unwrap().to_owned(),
            answer["command"].as_str().map(str::to_owned),
        )
    }
}

fn entry(config: &Path) -> Value {
    let text = std::fs::read_to_string(config).unwrap();
    let config: Value = serde_json::from_str(&text).unwrap();
    config["agent_servers"]["Refact"].clone()
}

#[test]
fn an_editor_is_set_up_repaired_and_left_as_it_was() {
    let user = User::new();
    let config = user.config();
    let program = user.refact.to_str().unwrap();
    let answer = |code, status: &str, command: Option<&str>| {
        (code, status.to_owned(), command.map(str::to_owned))
    };

    assert_eq!(user.run(&["--check"]), answer(0, "absent", Some(program)));
    assert!(!config.exists());
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    let original = "{\n  \"agent_servers\": {\n    \"Other\": {\"command\": \"/x\"}\n  }\n}\n";
    std::fs::write(&config, original).unwrap();
    assert_eq!(user.run(&["--check"]), answer(0, "absent", Some(program)));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);

    assert_eq!(user.run(&[]), answer(0, "added", Some(program)));
    let added = json!({"command": program, "args": ["acp"], "use_idea_mcp": true});
    assert_eq!(entry(&config), added);
    for args in [&["--check"][..], &[]] {
        assert_eq!(user.run(args), answer(0, "unchanged", Some(program)));
    }

    // Refact moved.
    let old = "/gone/refact";
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace(program, old)).unwrap();
    assert_eq!(user.run(&["--check"]), answer(0, "updated", Some(old)));
    assert_eq!(entry(&config)["command"], old);
    assert_eq!(user.run(&[]), answer(0, "updated", Some(program)));
    assert_eq!(entry(&config), added);

    assert_eq!(user.run(&["--remove"]), answer(0, "removed", Some(program)));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    assert_eq!(user.run(&["--remove"]), answer(0, "absent", None));

    // The IDE runs this one in WSL.
    let foreign = "/home/ada/.refact/bin/refact";
    let theirs = json!({"agent_servers": {"Refact": {"command": foreign, "args": ["acp"],
        "execution_environment": {"type": "wsl"}}}});
    std::fs::write(&config, theirs.to_string()).unwrap();
    let conflict = |code| answer(code, "conflict", Some(foreign));
    assert_eq!(user.run(&["--check"]), conflict(0));
    assert_eq!(user.run(&[]), conflict(1));
    assert_eq!(user.run(&["--remove"]), conflict(1));
    let kept = std::fs::read_to_string(&config).unwrap();
    assert_eq!(kept, theirs.to_string());
    assert_eq!(
        user.run(&["--replace"]),
        answer(0, "updated", Some(program))
    );
    assert_eq!(entry(&config), added);

    std::fs::write(&config, "{").unwrap();
    assert_eq!(user.run(&[]), answer(1, "invalid_json", None));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), "{");
}

#[test]
fn people_read_text_and_wrong_options_are_refused() {
    let user = User::new();
    let run = |args: &[&str]| -> (i32, String, String) {
        let Output {
            status,
            stdout,
            stderr,
        } = user.setup(args).output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (status.code().unwrap(), text(stdout), text(stderr))
    };
    let (code, out, err) = run(&[]);
    let (file, program) = (user.config(), &user.refact);
    let added = format!(
        "Added Refact to {}, starting {}\n",
        file.display(),
        program.display()
    );
    assert_eq!((code, out, err), (0, added, String::new()));

    std::fs::write(&file, "{\"agent_servers\": {\"Refact\": null}}").unwrap();
    let (code, out, err) = run(&[]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.contains("--replace"), "{err}");

    let (code, out, err) = run(&["--check", "--remove"]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("exclude each other"), "{err}");
}

#[test]
fn two_setups_do_not_undo_each_other() {
    let user = User::new();
    let config = user.config();
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "{}").unwrap();
    let mut file = lock::open_lock(&user.home.path().join(".cache/refact/acp-setup.lock")).unwrap();
    let first = lock::try_lock(&mut file).unwrap();
    let mut second = user.setup(&[]).stdout(Stdio::null()).spawn().unwrap();
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(second.try_wait().unwrap(), None);
    }
    std::fs::write(&config, "{\"agent_servers\": {\"Other\": {}}}").unwrap();
    drop(first);
    assert!(second.wait().unwrap().success());
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains("Other"), "{text}");
    assert_eq!(entry(&config)["args"], json!(["acp"]));
}
