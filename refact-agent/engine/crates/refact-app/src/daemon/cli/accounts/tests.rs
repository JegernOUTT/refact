use std::fs;

use refact_auth_core::{InviteAccess, InviteExpiry, InviteRole, ProjectId, SignInError};
use serde_json::Value;
use tempfile::TempDir;

use super::*;
use crate::cli_dispatch::{self, RefactCliCommand};

const SETUP: &[&str] = &["multi-user", "on", "--admin", "Alice", "--password-stdin"];
const RESET: &[&str] = &["users", "reset-password", "bOB", "--password-stdin"];
const PASSWORD: &str = "fixture passphrase";

fn files(dir: &TempDir) -> LocalFiles {
    LocalFiles {
        accounts: dir.path().join("config/multiuser.json"),
        config: dir.path().join("config/daemon.yaml"),
        discovery: dir.path().join("daemon.json"),
    }
}

async fn invoke(files: &LocalFiles, args: &[&str], input: Option<&str>) -> Result<Value, CliError> {
    let argv = std::iter::once("refact")
        .chain(args.iter().copied())
        .chain(["--json"]);
    let RefactCliCommand::Control(options) = cli_dispatch::parse_from(argv).unwrap() else {
        panic!("expected control command")
    };
    assert!(options.json_output());
    let CliCommand::Accounts {
        command,
        json,
    } = options.command
    else {
        panic!("expected local account command")
    };
    let mut out = Vec::new();
    let code = files
        .run(command, json, &mut out, || {
            read_password(input.expect("unexpected stdin read").as_bytes(), false)
        })
        .await
        .inspect_err(|error| {
            assert_eq!(error.exit_code, 1);
            assert!(out.is_empty());
        })?;
    assert_eq!(code, 0);
    Ok(serde_json::from_slice(&out).unwrap())
}

#[test]
fn account_usage_rejects_unsafe_or_incomplete_commands_without_echoing_arguments() {
    for args in [
        "users",
        "users reset-password Bob",
        "users remove",
        "users list --password-stdin",
        "users remove Bob --password-stdin",
        "users reset-password Bob --password-stdin fixture-secret",
        "users reset-password Bob --password=fixture-secret",
        "users --password fixture-secret",
        "multi-user on --experimental",
        "multi-user on --admin Alice --admin Alice --password-stdin",
        "multi-user status --experimental",
        "multi-user on --admin Alice",
        "multi-user on --password-stdin",
        "multi-user on --admin Alice --password-stdin fixture-secret",
        "multi-user off --admin Alice",
        "multi-user on --experimental --experimental",
    ] {
        let argv = std::iter::once("refact")
            .chain(args.split_whitespace())
            .chain(["--json"]);
        let error = cli_dispatch::parse_from(argv).unwrap_err();
        assert_eq!(error.exit_code, 2);
        assert!(error.json);
        assert!(!error.message.contains("fixture-secret"));
    }
    for (group, help) in [("users", USERS_HELP), ("multi-user", MODE_HELP)] {
        let RefactCliCommand::Help(text) =
            cli_dispatch::parse_from(["refact", group, "--help"]).unwrap()
        else {
            panic!("expected command help")
        };
        assert_eq!(text, help);
        assert!(text.contains("--password-stdin"));
        assert!(cli_dispatch::help_text().contains(&format!("    {group} ")));
    }
}

#[tokio::test]
async fn longest_cli_password_round_trips_through_the_native_form() {
    use refact_lsp::host::auth_tokens::browser_form::parse_sign_in_form;
    let dir = tempfile::tempdir().unwrap();
    let files = files(&dir);
    let password = "+".repeat(4096);
    invoke(&files, SETUP, Some(&password)).await.unwrap();
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("username", "Alice")
        .append_pair("password", &password)
        .finish();
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().unwrap(),
    );
    let form = parse_sign_in_form(&headers, body.as_bytes()).unwrap();
    let store = AccountStore::new(files.accounts).unwrap();
    assert!(store.sign_in(form.username(), form.password()).is_ok());
}

#[test]
fn stdin_refuses_terminal_invalid_and_multiple_lines_without_disclosing_input() {
    assert_eq!(
        read_password(b"  spaces matter  \r\n".as_slice(), false).unwrap(),
        "  spaces matter  "
    );
    for (input, terminal) in [
        (b"fixture-secret".as_slice(), true),
        (b"fixture-secret\nsecond", false),
        (b"fixture-secret\xff", false),
        (b"\n", false),
        (&[b'x'; 4097], false),
    ] {
        let error = read_password(input, terminal).unwrap_err();
        assert_eq!(error.exit_code, 1);
        assert!(!error.message.contains("fixture-secret"));
    }
}

#[tokio::test]
async fn first_setup_is_explicit_and_reenabling_preserves_the_owner() {
    let dir = TempDir::new().unwrap();
    let files = files(&dir);
    let status = ["multi-user", "status"];
    let off = ["multi-user", "off"];
    let on = ["multi-user", "on"];
    assert_eq!(
        invoke(&files, &status, None).await.unwrap(),
        json!({"mode":"off", "initialized":false})
    );
    assert_eq!(
        invoke(&files, &["users", "list"], None).await.unwrap(),
        json!({"users":[]})
    );
    assert_eq!(
        invoke(&files, &off, None).await.unwrap(),
        json!({"mode":"off"})
    );
    assert!(invoke(&files, &on, None)
        .await
        .unwrap_err()
        .message
        .contains("--admin"));
    assert!(!files.accounts.parent().unwrap().exists());
    for input in ["", "fixture-secret\nsecond"] {
        let error = invoke(&files, SETUP, Some(input)).await.unwrap_err();
        assert!(!error.message.contains("fixture-secret"));
        assert!(!files.accounts.parent().unwrap().exists());
    }
    assert_eq!(
        invoke(&files, SETUP, Some("x")).await.unwrap(),
        json!({"mode":"on"})
    );
    let store = AccountStore::new(files.accounts.clone()).unwrap();
    let alice = store.sign_in("Alice", "x").unwrap();
    assert_eq!(store.state().unwrap().owner(), Some(alice.account().id()));
    assert_eq!(
        invoke(&files, &off, None).await.unwrap(),
        json!({"mode":"off"})
    );
    let before = fs::read(&files.accounts).unwrap();
    assert_eq!(
        invoke(&files, &status, None).await.unwrap(),
        json!({"mode":"off", "initialized":true})
    );
    for args in [SETUP, RESET, &["users", "remove", "Alice"]] {
        invoke(&files, args, None).await.unwrap_err();
    }
    assert_eq!(fs::read(&files.accounts).unwrap(), before);
    assert_eq!(
        invoke(&files, &on, None).await.unwrap(),
        json!({"mode":"on"})
    );
    let state = store.state().unwrap();
    assert_eq!(state.mode(), MultiUserMode::On);
    assert_eq!(state.owner(), Some(alice.account().id()));
    assert!(!files.discovery.exists());
}

#[tokio::test]
async fn list_reset_and_remove_match_names_case_insensitively_and_protect_the_owner() {
    let dir = TempDir::new().unwrap();
    let files = files(&dir);
    invoke(&files, SETUP, Some(PASSWORD)).await.unwrap();
    let store = AccountStore::new(files.accounts.clone()).unwrap();
    let project = ProjectId::parse("atlas").unwrap();
    let role = InviteRole::User(InviteAccess::Everything {});
    let invite = store
        .issue_invite(&project, role, 1, InviteExpiry::Never, UNIX_EPOCH)
        .unwrap();
    let bob = store
        .redeem_invite(
            invite.code().as_str(),
            &project,
            "Bob",
            PASSWORD,
            UNIX_EPOCH,
        )
        .unwrap();
    assert!(store.complete_pending_grant(bob.grant().unwrap()).unwrap());
    let old_token = bob.session().token().as_str();
    assert!(store.session_account(old_token).unwrap().is_some());
    let list = ["users", "list"];
    let owner = json!({"username":"Alice", "role":"admin", "owner":true});
    assert_eq!(
        invoke(&files, &list, None).await.unwrap(),
        json!({"users":[owner, {"username":"Bob", "role":"user", "owner":false}]})
    );
    let before = fs::read(&files.accounts).unwrap();
    for args in [
        &["users", "reset-password", "ALICE", "--password-stdin"][..],
        &["users", "remove", "alice"],
    ] {
        assert_eq!(
            invoke(&files, args, None).await.unwrap_err().message,
            AdministrationError::OwnerProtected.to_string()
        );
    }
    for input in ["\n", "two\npasswords"] {
        invoke(&files, RESET, Some(input)).await.unwrap_err();
        assert_eq!(fs::read(&files.accounts).unwrap(), before);
    }
    assert_eq!(
        invoke(&files, RESET, Some(" é \n")).await.unwrap(),
        json!({"password_reset":"Bob"})
    );
    let new = store.sign_in("Bob", " é ").unwrap();
    assert_eq!(new.account().id(), bob.session().account().id());
    assert!(store.session_account(old_token).unwrap().is_none());
    for wrong in [PASSWORD, "é"] {
        assert_eq!(store.sign_in("Bob", wrong).err(), Some(SignInError::Denied));
    }
    let remove = ["users", "remove", "BOB"];
    assert_eq!(
        invoke(&files, &remove, None).await.unwrap(),
        json!({"removed":"Bob"})
    );
    assert!(store
        .session_account(new.token().as_str())
        .unwrap()
        .is_none());
    assert_eq!(
        invoke(&files, &list, None).await.unwrap(),
        json!({"users":[owner]})
    );
    assert_eq!(
        invoke(&files, &remove, None).await.unwrap_err().message,
        AdministrationError::UnknownAccount.to_string()
    );
}

#[tokio::test]
async fn a_malformed_store_is_never_treated_as_an_empty_setup() {
    let dir = TempDir::new().unwrap();
    let files = files(&dir);
    fs::create_dir(files.accounts.parent().unwrap()).unwrap();
    let malformed = br#"{"password_hash":"fixture-secret""#;
    fs::write(&files.accounts, malformed).unwrap();
    for args in [SETUP, &["multi-user", "status"], &["users", "list"]] {
        let error = invoke(&files, args, None).await.unwrap_err();
        assert_eq!(error.message, AccountStoreError::Malformed.to_string());
        assert_eq!(fs::read(&files.accounts).unwrap().as_slice(), malformed);
    }
}

#[tokio::test]
async fn off_requires_independent_lan_auth_and_refuses_unreadable_configuration() {
    let dir = TempDir::new().unwrap();
    let files = files(&dir);
    invoke(&files, SETUP, Some(PASSWORD)).await.unwrap();
    let before = fs::read(&files.accounts).unwrap();
    let off = ["multi-user", "off"];
    for yaml in [
        "bind: 0.0.0.0",
        "bind: '::'\nauth: {enabled: true, username: alice}",
        "bind: 192.0.2.8\nauth: {enabled: false, token: fixture-secret}",
        "bind: 0.0.0.0\nauth: {enabled: true, token: '  '}",
        "auth: {enabled: fixture-secret}",
    ] {
        fs::write(&files.config, yaml).unwrap();
        let error = invoke(&files, &off, None).await.unwrap_err();
        assert!(!error.message.contains("fixture-secret"));
        assert_eq!(fs::read(&files.accounts).unwrap(), before);
    }
    fs::write(&files.config, "bind: '::1'").unwrap();
    fs::write(&files.discovery, "not valid json").unwrap();
    invoke(&files, &off, None).await.unwrap_err();
    assert_eq!(fs::read(&files.accounts).unwrap(), before);
    fs::remove_file(&files.discovery).unwrap();
    for yaml in [
        "bind: '::1'",
        "bind: '::'\nauth: {enabled: true, username: alice, password: fixture-password}",
        "bind: 0.0.0.0\nauth: {enabled: true, token: fixture-token}",
    ] {
        fs::write(&files.config, yaml).unwrap();
        assert_eq!(
            invoke(&files, &off, None).await.unwrap(),
            json!({"mode":"off"})
        );
        assert_eq!(
            AccountStore::new(files.accounts.clone())
                .unwrap()
                .state()
                .unwrap()
                .mode(),
            MultiUserMode::Off
        );
        invoke(&files, &["multi-user", "on"], None).await.unwrap();
    }
}
