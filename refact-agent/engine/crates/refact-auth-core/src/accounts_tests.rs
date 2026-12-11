use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use serde_json::{json, Value};
use tempfile::TempDir;

use crate::accounts::NewAdmin;
use crate::store_file::StoreFileError;
use crate::{
    hash_password, verify_password, AccountId, AccountRole, AccountState, AccountStore,
    AccountStoreError, AccountSummary, Inconsistency, MultiUserMode, PasswordError, StorageError,
    UsernameError,
};

const FILE: &str = "multiuser.json";
const LOCK: &str = "multiuser.json.lock";
const PASSWORD: &str = "correct horse battery staple";
const OWNER_ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER_ID: &str = "fedcba9876543210fedcba9876543210";
const VERIFIER: &str = "$argon2id$v=19$m=19456,t=2,p=1$c2VjcmV0LXNhbHQ$c2VjcmV0LXZlcmlmaWVy";

fn store_in(dir: &Path) -> AccountStore {
    AccountStore::new(dir.join(FILE)).expect("fixture store path is absolute")
}

fn written(content: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join(FILE), content).unwrap();
    dir
}

fn bootstrap(store: &AccountStore, username: &str, password: &str) -> AccountSummary {
    store
        .bootstrap_first_admin(username, password)
        .unwrap_or_else(|error| panic!("bootstrapping {username:?} failed: {error:?}"))
}

fn refused(result: Result<AccountSummary, AccountStoreError>) -> AccountStoreError {
    match result {
        Ok(summary) => panic!("unexpectedly created {summary:?}"),
        Err(error) => error,
    }
}

fn loaded(store: &AccountStore) -> AccountState {
    store
        .state()
        .unwrap_or_else(|error| panic!("reading the account store failed: {error:?}"))
}

fn unloadable(store: &AccountStore) -> AccountStoreError {
    match store.state() {
        Ok(state) => panic!("unexpectedly read {state:?}"),
        Err(error) => error,
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn persisted(dir: &Path) -> Value {
    serde_json::from_slice(&fs::read(dir.join(FILE)).unwrap()).unwrap()
}

fn persisted_verifier(dir: &Path) -> String {
    persisted(dir)["accounts"][0]["password_hash"]
        .as_str()
        .expect("the first admin has a stored verifier")
        .to_owned()
}

fn account(id: &str, username: &str, role: &str) -> Value {
    account_with_verifier(id, username, role, VERIFIER)
}

fn account_with_verifier(id: &str, username: &str, role: &str, verifier: &str) -> Value {
    json!({"id": id, "username": username, "role": role, "password_hash": verifier})
}

fn document(mode: &str, owner: Value, accounts: Vec<Value>) -> Value {
    json!({"version": 1, "mode": mode, "owner_account_id": owner, "accounts": accounts})
}

fn enabled() -> Value {
    document(
        "on",
        json!(OWNER_ID),
        vec![account(OWNER_ID, "Alice", "admin")],
    )
}

fn edited(mut document: Value, edit: impl FnOnce(&mut Value)) -> String {
    edit(&mut document);
    document.to_string()
}

fn removed(mut document: Value, field: &str) -> String {
    document
        .as_object_mut()
        .unwrap()
        .remove(field)
        .expect("the fixture field exists");
    document.to_string()
}

fn raw(template: &str) -> String {
    template
        .replace("OWNER", OWNER_ID)
        .replace("OTHER", OTHER_ID)
        .replace("VERIFIER", VERIFIER)
}

fn raw_enabled(records: &str) -> String {
    raw(&format!(
        r#"{{"version":1,"mode":"on","owner_account_id":"OWNER","accounts":[{records}]}}"#
    ))
}

fn invalid_verifiers() -> Vec<String> {
    let (without_output, output) = VERIFIER.rsplit_once('$').expect("output field");
    let (without_salt, _) = without_output.rsplit_once('$').expect("salt field");
    vec![
        String::new(),
        PASSWORD.to_owned(),
        VERIFIER[1..].to_owned(),
        format!(" {VERIFIER}"),
        format!("{VERIFIER}\n"),
        format!("{VERIFIER}$"),
        without_output.to_owned(),
        without_salt.to_owned(),
        format!("{without_salt}$c2FsdA${output}"),
        VERIFIER.replace("m=19456,", "m=7,"),
        VERIFIER.replace("t=2,", "t=0,"),
        VERIFIER.replace("p=1$", "p=0$"),
        VERIFIER.replace("p=1$", "p=1,x=1$"),
        VERIFIER.replace("$argon2id$", "$argon2i$"),
        VERIFIER.replace("$argon2id$", "$argon2d$"),
        VERIFIER.replace("$v=19$", "$v=16$"),
        VERIFIER.replace("$v=19$", "$"),
        "$scrypt$ln=16,r=8,p=1$aM15713r3Xsvxbi31lqr1Q$nFNh2CVHVjNldFVKDHDlm4CbdRSCdEBsjjJxD+iCs5E"
            .to_owned(),
    ]
}

fn assert_summary(summary: &AccountSummary, id: &str, username: &str, role: AccountRole) {
    assert_eq!(summary.id().as_str(), id);
    assert_eq!(summary.username().as_str(), username);
    assert_eq!(summary.role(), role);
}

fn assert_refused_without_change(case: &str, content: &str, expected: AccountStoreError) {
    let dir = written(content);
    let store = store_in(dir.path());
    assert_eq!(store.state().err(), Some(expected), "{case}");
    assert_eq!(
        store.bootstrap_first_admin("Mallory", PASSWORD).err(),
        Some(expected),
        "{case}"
    );
    assert!(
        fs::read(dir.path().join(FILE)).unwrap() == content.as_bytes(),
        "{case}: the refused document was changed"
    );
    assert_eq!(names(dir.path()), [FILE, LOCK], "{case}");
}

#[test]
fn absent_store_reads_disabled_without_owner_or_accounts() {
    let dir = TempDir::new().unwrap();
    let state = loaded(&store_in(dir.path()));
    assert_eq!(state.mode(), MultiUserMode::Off);
    assert_eq!(state.owner(), None);
    assert!(state.accounts().is_empty());
    assert!(names(dir.path()).is_empty());
}

#[test]
fn first_admin_is_the_enabled_owner_and_survives_reopening() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    let admin = bootstrap(&store, "Alice.Admin", PASSWORD);
    let id = admin.id().as_str();
    assert_eq!(id.len(), 32);
    assert!(
        id.bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "{id}"
    );
    assert_summary(&admin, id, "Alice.Admin", AccountRole::Admin);
    assert_eq!(admin.username().key(), "alice.admin");

    for state in [loaded(&store), loaded(&store_in(dir.path()))] {
        assert_eq!(state.mode(), MultiUserMode::On);
        assert_eq!(state.owner(), Some(admin.id()));
        assert_eq!(state.accounts().len(), 1);
        assert_summary(&state.accounts()[0], id, "Alice.Admin", AccountRole::Admin);
        assert_eq!(state.accounts()[0].username().key(), "alice.admin");
    }
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn every_first_admin_gets_a_fresh_account_id() {
    let first = TempDir::new().unwrap();
    let second = TempDir::new().unwrap();
    let one = bootstrap(&store_in(first.path()), "Alice", PASSWORD);
    let other = bootstrap(&store_in(second.path()), "Alice", PASSWORD);
    assert_ne!(one.id(), other.id());
}

#[test]
fn persisted_document_keeps_only_an_argon2id_verifier() {
    let dir = TempDir::new().unwrap();
    let admin = bootstrap(&store_in(dir.path()), "Alice.Admin", PASSWORD);
    let raw = fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert!(!raw.contains(PASSWORD), "{raw}");
    let verifier = persisted_verifier(dir.path());
    assert!(verifier.starts_with("$argon2id$v=19$"), "{verifier}");
    assert_eq!(
        persisted(dir.path()),
        json!({
            "version": 1,
            "mode": "on",
            "owner_account_id": admin.id().as_str(),
            "accounts": [{
                "id": admin.id().as_str(),
                "username": "Alice.Admin",
                "role": "admin",
                "password_hash": verifier
            }]
        })
    );

    assert_eq!(verify_password(PASSWORD, &verifier), Ok(true));
    for wrong in [
        "",
        "correct horse battery",
        "Correct horse battery staple",
        "correct horse battery staple ",
    ] {
        assert_eq!(verify_password(wrong, &verifier), Ok(false), "{wrong:?}");
    }
}

#[test]
fn summaries_and_errors_carry_no_credentials() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    let admin = bootstrap(&store, "Alice.Admin", PASSWORD);
    let verifier = persisted_verifier(dir.path());
    let error = refused(store.bootstrap_first_admin("Mallory", PASSWORD));
    let rendered = [
        format!("{admin:?}"),
        format!("{:?}", loaded(&store)),
        format!("{error:?}"),
        error.to_string(),
    ];
    for text in &rendered {
        for secret in [PASSWORD, verifier.as_str(), "argon2", "password_hash"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[test]
fn a_second_bootstrap_is_refused_and_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    let admin = bootstrap(&store, "Alice.Admin", PASSWORD);
    let before = fs::read(dir.path().join(FILE)).unwrap();

    for (username, password) in [
        ("Mallory", "mallory's password"),
        ("Alice.Admin", PASSWORD),
        ("ALICE.ADMIN", "mallory's password"),
    ] {
        let attempt = store_in(dir.path()).bootstrap_first_admin(username, password);
        assert_eq!(
            refused(attempt),
            AccountStoreError::AlreadyInitialized,
            "{username}"
        );
        assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
    }

    let state = loaded(&store);
    assert_eq!(state.mode(), MultiUserMode::On);
    assert_eq!(state.owner(), Some(admin.id()));
    assert_eq!(state.accounts().len(), 1);
    assert_summary(
        &state.accounts()[0],
        admin.id().as_str(),
        "Alice.Admin",
        AccountRole::Admin,
    );
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn a_disabled_store_with_an_owner_refuses_a_replacement_owner() {
    let content = document(
        "off",
        json!(OWNER_ID),
        vec![account(OWNER_ID, "Alice", "admin")],
    )
    .to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    let state = loaded(&store);
    assert_eq!(state.mode(), MultiUserMode::Off);
    assert_eq!(state.owner().map(AccountId::as_str), Some(OWNER_ID));
    assert_eq!(state.accounts().len(), 1);
    assert_summary(&state.accounts()[0], OWNER_ID, "Alice", AccountRole::Admin);

    assert_eq!(
        refused(store.bootstrap_first_admin("Mallory", PASSWORD)),
        AccountStoreError::AlreadyInitialized
    );
    assert_eq!(fs::read_to_string(dir.path().join(FILE)).unwrap(), content);
}

#[test]
fn an_explicitly_disabled_empty_document_is_not_initialized() {
    let dir = written(&document("off", Value::Null, Vec::new()).to_string());
    let store = store_in(dir.path());
    let state = loaded(&store);
    assert_eq!(state.mode(), MultiUserMode::Off);
    assert_eq!(state.owner(), None);
    assert!(state.accounts().is_empty());

    let admin = bootstrap(&store, "Alice", PASSWORD);
    let state = loaded(&store);
    assert_eq!(state.mode(), MultiUserMode::On);
    assert_eq!(state.owner(), Some(admin.id()));
    assert_eq!(state.accounts().len(), 1);
}

#[test]
fn valid_documents_reload_without_being_rewritten() {
    let third = "00000000000000000000000000000000";
    let cases = [
        (
            enabled().to_string(),
            vec![(OWNER_ID, "Alice", AccountRole::Admin)],
        ),
        (
            document(
                "on",
                json!(OWNER_ID),
                vec![
                    account(OWNER_ID, "Alice", "admin"),
                    account(OTHER_ID, "Bob", "user"),
                    account(third, "carol_2", "admin"),
                ],
            )
            .to_string(),
            vec![
                (OWNER_ID, "Alice", AccountRole::Admin),
                (OTHER_ID, "Bob", AccountRole::User),
                (third, "carol_2", AccountRole::Admin),
            ],
        ),
    ];
    for (content, expected) in cases {
        let dir = written(&content);
        let state = loaded(&store_in(dir.path()));
        assert_eq!(state.mode(), MultiUserMode::On);
        assert_eq!(state.owner().map(AccountId::as_str), Some(OWNER_ID));
        assert_eq!(state.accounts().len(), expected.len());
        for (summary, (id, username, role)) in state.accounts().iter().zip(expected) {
            assert_summary(summary, id, username, role);
        }
        assert_eq!(fs::read_to_string(dir.path().join(FILE)).unwrap(), content);
        assert_eq!(names(dir.path()), [FILE]);
    }
}

#[test]
fn invalid_bootstrap_inputs_are_refused_before_anything_is_written() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    let cases = [
        (
            "a",
            PASSWORD,
            AccountStoreError::Username(UsernameError::InvalidLength),
        ),
        (
            "-alice",
            PASSWORD,
            AccountStoreError::Username(UsernameError::InvalidFirstCharacter),
        ),
        (
            "alice smith",
            PASSWORD,
            AccountStoreError::Username(UsernameError::InvalidCharacter),
        ),
        (
            "Owner",
            PASSWORD,
            AccountStoreError::Username(UsernameError::Reserved),
        ),
        (
            "chat-42",
            PASSWORD,
            AccountStoreError::Username(UsernameError::LooksLikeChatAlias),
        ),
        (
            "Alice",
            "",
            AccountStoreError::Password(PasswordError::TooShort),
        ),
        (
            "Alice",
            "seven c",
            AccountStoreError::Password(PasswordError::TooShort),
        ),
    ];
    for (username, password, expected) in cases {
        assert_eq!(
            refused(store.bootstrap_first_admin(username, password)),
            expected,
            "{username:?} {password:?}"
        );
        assert!(names(dir.path()).is_empty());
    }
    let state = loaded(&store);
    assert_eq!(state.mode(), MultiUserMode::Off);
    assert_eq!(state.owner(), None);
}

#[test]
fn malformed_documents_are_errors_and_stay_unchanged() {
    let cases = [
        String::new(),
        "{\"version\":1".to_owned(),
        "null".to_owned(),
        "[1]".to_owned(),
        "{}".to_owned(),
        removed(enabled(), "version"),
        edited(enabled(), |doc| doc["version"] = json!("1")),
        edited(enabled(), |doc| doc["version"] = json!(1.0)),
        edited(enabled(), |doc| doc["version"] = json!(-1)),
        edited(enabled(), |doc| doc["mode"] = json!("enabled")),
        removed(enabled(), "mode"),
        removed(enabled(), "accounts"),
        edited(enabled(), |doc| doc["accounts"] = json!({})),
        edited(enabled(), |doc| doc["owner_account_id"] = json!(7)),
        edited(enabled(), |doc| doc["sessions"] = json!([])),
        edited(enabled(), |doc| doc["accounts"][0]["role"] = json!("owner")),
        edited(enabled(), |doc| {
            doc["accounts"][0]["password"] = json!(PASSWORD)
        }),
        edited(enabled(), |doc| {
            doc["accounts"][0]
                .as_object_mut()
                .unwrap()
                .remove("password_hash");
        }),
    ];
    for (index, content) in cases.iter().enumerate() {
        assert_refused_without_change(
            &format!("malformed document {index}"),
            content,
            AccountStoreError::Malformed,
        );
    }
}

#[test]
fn unsupported_versions_are_refused_even_with_unknown_content() {
    let cases = [
        edited(enabled(), |doc| doc["version"] = json!(0)),
        edited(enabled(), |doc| doc["version"] = json!(2)),
        edited(enabled(), |doc| {
            doc["version"] = json!(2);
            doc["sessions"] = json!([{"token": "opaque"}]);
            doc["accounts"][0]["disabled"] = json!(true);
        }),
        json!({"version": 99}).to_string(),
    ];
    for (index, content) in cases.iter().enumerate() {
        assert_refused_without_change(
            &format!("unsupported document {index}"),
            content,
            AccountStoreError::UnsupportedVersion,
        );
    }
}

#[test]
fn inconsistent_documents_are_errors_and_stay_unchanged() {
    let alice = || account(OWNER_ID, "Alice", "admin");
    let with_alice = |other: Value| document("on", json!(OWNER_ID), vec![alice(), other]);
    let cases = [
        (
            document("on", Value::Null, vec![alice()]),
            Inconsistency::MissingOwner,
        ),
        (
            document("off", Value::Null, vec![alice()]),
            Inconsistency::MissingOwner,
        ),
        (
            document("on", Value::Null, Vec::new()),
            Inconsistency::MissingOwner,
        ),
        (
            document("on", json!(OTHER_ID), vec![alice()]),
            Inconsistency::UnknownOwner,
        ),
        (
            document("off", json!(OWNER_ID), Vec::new()),
            Inconsistency::UnknownOwner,
        ),
        (
            document(
                "on",
                json!(OWNER_ID),
                vec![account(OWNER_ID, "Alice", "user")],
            ),
            Inconsistency::OwnerNotAdmin,
        ),
        (
            document("on", json!(OWNER_ID.to_uppercase()), vec![alice()]),
            Inconsistency::InvalidAccountId,
        ),
        (
            document("on", json!(""), vec![alice()]),
            Inconsistency::InvalidAccountId,
        ),
        (
            with_alice(account("", "Bob", "user")),
            Inconsistency::InvalidAccountId,
        ),
        (
            with_alice(account(&OTHER_ID.to_uppercase(), "Bob", "user")),
            Inconsistency::InvalidAccountId,
        ),
        (
            with_alice(account(
                "01234567-89ab-cdef-0123-456789abcdef",
                "Bob",
                "user",
            )),
            Inconsistency::InvalidAccountId,
        ),
        (
            with_alice(account(&format!("{OTHER_ID}0"), "Bob", "user")),
            Inconsistency::InvalidAccountId,
        ),
        (
            with_alice(account("g123456789abcdef0123456789abcdef", "Bob", "user")),
            Inconsistency::InvalidAccountId,
        ),
        (
            document(
                "on",
                json!(OWNER_ID),
                vec![account(OWNER_ID, "owner", "admin")],
            ),
            Inconsistency::InvalidUsername,
        ),
        (
            with_alice(account(OTHER_ID, "bob smith", "user")),
            Inconsistency::InvalidUsername,
        ),
        (
            with_alice(account(OTHER_ID, "ALICE", "user")),
            Inconsistency::DuplicateUsername,
        ),
        (
            with_alice(account(OWNER_ID, "Bob", "user")),
            Inconsistency::DuplicateAccountId,
        ),
    ];
    for (index, (document, problem)) in cases.into_iter().enumerate() {
        assert_refused_without_change(
            &format!("{problem:?} document {index}"),
            &document.to_string(),
            AccountStoreError::Inconsistent(problem),
        );
    }
}

#[test]
fn valid_password_verifiers_reload_after_reopening_without_rewrite() {
    let cases = [
        (
            "library default verifier",
            hash_password(PASSWORD).expect("the fixture password is long enough"),
        ),
        ("default cost fixture", VERIFIER.to_owned()),
        (
            "minimum cost",
            VERIFIER.replace("m=19456,t=2,p=1", "m=8,t=1,p=1"),
        ),
        (
            "higher cost",
            VERIFIER.replace("m=19456,t=2,p=1", "m=65536,t=3,p=4"),
        ),
    ];
    for (case, verifier) in &cases {
        let content = document(
            "on",
            json!(OWNER_ID),
            vec![
                account_with_verifier(OWNER_ID, "Alice", "admin", verifier),
                account_with_verifier(OTHER_ID, "Bob", "user", verifier),
            ],
        )
        .to_string();
        let dir = written(&content);
        let store = store_in(dir.path());
        for state in [store.state(), store_in(dir.path()).state()] {
            let state = state.unwrap_or_else(|error| panic!("{case}: {error:?}"));
            assert_eq!(state.mode(), MultiUserMode::On, "{case}");
            assert_eq!(
                state.owner().map(AccountId::as_str),
                Some(OWNER_ID),
                "{case}"
            );
            assert_eq!(state.accounts().len(), 2, "{case}");
            assert_summary(&state.accounts()[0], OWNER_ID, "Alice", AccountRole::Admin);
            assert_summary(&state.accounts()[1], OTHER_ID, "Bob", AccountRole::User);
            assert!(
                !format!("{state:?}").contains(verifier.as_str()),
                "{case}: the state discloses the verifier"
            );
        }
        assert!(
            fs::read(dir.path().join(FILE)).unwrap() == content.as_bytes(),
            "{case}: the document was rewritten"
        );
        assert_eq!(names(dir.path()), [FILE], "{case}");
    }
}

#[test]
fn invalid_password_verifiers_are_refused_without_change_or_disclosure() {
    let expected = AccountStoreError::Inconsistent(Inconsistency::InvalidPasswordVerifier);
    let owned_by = |mode: &str, verifier: &str| {
        document(
            mode,
            json!(OWNER_ID),
            vec![account_with_verifier(OWNER_ID, "Alice", "admin", verifier)],
        )
        .to_string()
    };
    let verifiers = invalid_verifiers();
    for (index, verifier) in verifiers.iter().enumerate() {
        assert_refused_without_change(
            &format!("owner verifier {index}"),
            &owned_by("on", verifier),
            expected,
        );
    }
    let others = [
        String::new(),
        PASSWORD.to_owned(),
        VERIFIER.replace("m=19456,", "m=7,"),
    ];
    for (index, verifier) in others.iter().enumerate() {
        let second = document(
            "on",
            json!(OWNER_ID),
            vec![
                account(OWNER_ID, "Alice", "admin"),
                account_with_verifier(OTHER_ID, "Bob", "user", verifier),
            ],
        );
        assert_refused_without_change(
            &format!("second account verifier {index}"),
            &second.to_string(),
            expected,
        );
        assert_refused_without_change(
            &format!("disabled owner verifier {index}"),
            &owned_by("off", verifier),
            expected,
        );
    }
    for text in [format!("{expected:?}"), expected.to_string()] {
        for secret in ["argon2", "password_hash", PASSWORD] {
            assert!(!text.contains(secret), "the error discloses a credential");
        }
        for (index, verifier) in verifiers.iter().enumerate() {
            assert!(
                verifier.is_empty() || !text.contains(verifier.as_str()),
                "the error discloses verifier {index}"
            );
        }
    }
}

#[test]
fn unambiguous_raw_documents_load_and_initialize() {
    let escaped_disabled =
        raw(r#"{"accounts":[],"owner_account_id":null,"m\u006fde":"off","v\u0065rsion":1}"#);
    let cases = [
        (
            raw(r#"{"version":1,"mode":"off","owner_account_id":null,"accounts":[]}"#),
            MultiUserMode::Off,
            None,
            Vec::new(),
        ),
        (
            escaped_disabled.clone(),
            MultiUserMode::Off,
            None,
            Vec::new(),
        ),
        (
            raw_enabled(concat!(
                r#"{"id":"OWNER","username":"Alice","role":"admin","password_hash":"VERIFIER"},"#,
                r#"{"id":"OTHER","usern\u0061me":"Bob","r\u006fle":"user","password_hash":"VERIFIER"}"#
            )),
            MultiUserMode::On,
            Some(OWNER_ID),
            vec![
                (OWNER_ID, "Alice", AccountRole::Admin),
                (OTHER_ID, "Bob", AccountRole::User),
            ],
        ),
    ];
    for (index, (content, mode, owner, accounts)) in cases.into_iter().enumerate() {
        let dir = written(&content);
        let state = loaded(&store_in(dir.path()));
        assert_eq!(state.mode(), mode, "raw document {index}");
        assert_eq!(
            state.owner().map(AccountId::as_str),
            owner,
            "raw document {index}"
        );
        assert_eq!(
            state.accounts().len(),
            accounts.len(),
            "raw document {index}"
        );
        for (summary, (id, username, role)) in state.accounts().iter().zip(accounts) {
            assert_summary(summary, id, username, role);
        }
        assert!(
            fs::read(dir.path().join(FILE)).unwrap() == content.as_bytes(),
            "raw document {index} was rewritten"
        );
        assert_eq!(names(dir.path()), [FILE], "raw document {index}");
    }

    let dir = written(&escaped_disabled);
    let store = store_in(dir.path());
    let admin = bootstrap(&store, "Alice", PASSWORD);
    let state = loaded(&store);
    assert_eq!(state.mode(), MultiUserMode::On);
    assert_eq!(state.owner(), Some(admin.id()));
    assert_eq!(state.accounts().len(), 1);
    assert_summary(
        &state.accounts()[0],
        admin.id().as_str(),
        "Alice",
        AccountRole::Admin,
    );
}

#[test]
fn repeated_document_fields_are_malformed_and_stay_unchanged() {
    let cases = [
        raw(r#"{"version":1,"mode":"on","mode":"off","owner_account_id":null,"accounts":[]}"#),
        raw(r#"{"version":1,"mode":"off","mode":"off","owner_account_id":null,"accounts":[]}"#),
        raw(
            r#"{"version":1,"mode":"off","m\u006fde":"off","owner_account_id":null,"accounts":[]}"#,
        ),
        raw(r#"{"version":1,"version":1,"mode":"off","owner_account_id":null,"accounts":[]}"#),
        raw(r#"{"version":2,"mode":"off","owner_account_id":null,"accounts":[],"version":1}"#),
        raw(concat!(
            r#"{"version":1,"mode":"off","owner_account_id":"OWNER","#,
            r#""owner_account_id":null,"accounts":[]}"#
        )),
        raw(concat!(
            r#"{"version":1,"mode":"off","owner_account_id":null,"accounts":"#,
            r#"[{"id":"OWNER","username":"Alice","role":"admin","password_hash":"VERIFIER"}],"#,
            r#""accounts":[]}"#
        )),
        raw(r#"{"version":2,"sessions":[],"sessions":[]}"#),
    ];
    for (index, content) in cases.iter().enumerate() {
        assert_refused_without_change(
            &format!("repeated document field {index}"),
            content,
            AccountStoreError::Malformed,
        );
    }
}

#[test]
fn repeated_account_fields_are_malformed_and_stay_unchanged() {
    let cases = [
        r#"{"id":"OWNER","username":"Alice","role":"user","role":"admin","password_hash":"VERIFIER"}"#,
        r#"{"id":"OWNER","username":"Alice","role":"admin","role":"admin","password_hash":"VERIFIER"}"#,
        r#"{"id":"OTHER","id":"OWNER","username":"Alice","role":"admin","password_hash":"VERIFIER"}"#,
        r#"{"id":"OWNER","username":"Mallory","usern\u0061me":"Alice","role":"admin","password_hash":"VERIFIER"}"#,
        r#"{"id":"OWNER","username":"Alice","role":"admin","password_hash":"forged","password_hash":"VERIFIER"}"#,
        r#"{"id":"OWNER","username":"Alice","role":"admin","password_hash":"VERIFIER","p\u0061ssword_hash":"VERIFIER"}"#,
        concat!(
            r#"{"id":"OWNER","username":"Alice","role":"admin","password_hash":"VERIFIER"},"#,
            r#"{"id":"OTHER","username":"Bob","role":"user","role":"user","password_hash":"VERIFIER"}"#
        ),
    ];
    for (index, records) in cases.into_iter().enumerate() {
        assert_refused_without_change(
            &format!("repeated account field {index}"),
            &raw_enabled(records),
            AccountStoreError::Malformed,
        );
    }
}

#[test]
fn unambiguous_unknown_versions_stay_unsupported() {
    assert_refused_without_change(
        "unknown version 2 content",
        r#"{"version":2,"mode":null,"sessions":[{"ttl":0.5,"skew":-1,"pinned":false,"token":"x"}]}"#,
        AccountStoreError::UnsupportedVersion,
    );
}

#[test]
fn concurrent_first_admin_initializations_have_exactly_one_winner() {
    const ATTEMPTS: usize = 4;
    let password = |attempt: usize| format!("password number {attempt}");
    let dir = TempDir::new().unwrap();
    let barrier = Arc::new(Barrier::new(ATTEMPTS));
    let attempts: Vec<_> = (0..ATTEMPTS)
        .map(|attempt| {
            let store = store_in(dir.path());
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let admin = NewAdmin::prepare(&format!("admin_{attempt}"), &password(attempt));
                barrier.wait();
                store.create_first_admin(admin?)
            })
        })
        .collect();

    let mut winners = Vec::new();
    for (attempt, handle) in attempts.into_iter().enumerate() {
        match handle.join().unwrap() {
            Ok(admin) => winners.push((attempt, admin)),
            Err(error) => assert_eq!(
                error,
                AccountStoreError::AlreadyInitialized,
                "attempt {attempt}"
            ),
        }
    }
    assert_eq!(winners.len(), 1, "{winners:?}");
    let (winner, admin) = &winners[0];

    let state = loaded(&store_in(dir.path()));
    assert_eq!(state.mode(), MultiUserMode::On);
    assert_eq!(state.owner(), Some(admin.id()));
    assert_eq!(state.accounts().len(), 1);
    assert_summary(
        &state.accounts()[0],
        admin.id().as_str(),
        &format!("admin_{winner}"),
        AccountRole::Admin,
    );
    let verifier = persisted_verifier(dir.path());
    for attempt in 0..ATTEMPTS {
        assert_eq!(
            verify_password(&password(attempt), &verifier),
            Ok(attempt == *winner),
            "attempt {attempt}"
        );
    }
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn storage_failures_are_errors_not_a_disabled_store() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(FILE)).unwrap();
    let store = store_in(dir.path());
    let unreadable = |error: &AccountStoreError| {
        matches!(
            error,
            AccountStoreError::Storage(StorageError(StoreFileError::Unreadable(_)))
        )
    };
    let read = unloadable(&store);
    assert!(unreadable(&read), "{read:?}");
    let attempt = refused(store.bootstrap_first_admin("Alice", PASSWORD));
    assert!(unreadable(&attempt), "{attempt:?}");
    assert!(dir.path().join(FILE).is_dir());

    let missing = dir.path().join("missing");
    let nested = AccountStore::new(missing.join(FILE)).unwrap();
    assert_eq!(loaded(&nested).mode(), MultiUserMode::Off);
    assert_eq!(
        refused(nested.bootstrap_first_admin("Alice", PASSWORD)),
        AccountStoreError::Storage(StorageError(StoreFileError::Locking(
            io::ErrorKind::NotFound
        )))
    );
    assert!(!missing.exists());
}

#[test]
fn store_paths_must_be_absolute() {
    for path in [PathBuf::from(FILE), PathBuf::new()] {
        assert!(
            matches!(
                AccountStore::new(path.clone()),
                Err(AccountStoreError::Storage(StorageError(
                    StoreFileError::InvalidPath
                )))
            ),
            "{path:?}"
        );
    }
}

#[test]
fn store_failures_keep_corruption_and_unsynced_commits_distinct() {
    let kind = io::ErrorKind::Other;
    assert_eq!(
        AccountStoreError::from(StoreFileError::Corrupt),
        AccountStoreError::Malformed
    );
    assert_eq!(
        AccountStoreError::from(StoreFileError::Unsynced(kind)),
        AccountStoreError::Unsynced(kind)
    );
    for error in [
        StoreFileError::InvalidPath,
        StoreFileError::Unreadable(kind),
        StoreFileError::Locking(kind),
        StoreFileError::Encoding,
        StoreFileError::Writing(kind),
        StoreFileError::Publishing(kind),
    ] {
        assert_eq!(
            AccountStoreError::from(error),
            AccountStoreError::Storage(StorageError(error))
        );
    }
}

#[test]
fn errors_describe_the_failure_without_store_contents() {
    let kind = io::ErrorKind::PermissionDenied;
    let inconsistent = |problem| AccountStoreError::Inconsistent(problem).to_string();
    let cases = [
        (
            AccountStoreError::Username(UsernameError::Reserved).to_string(),
            "username is reserved".to_owned(),
        ),
        (
            AccountStoreError::Password(PasswordError::TooShort).to_string(),
            "password must be at least 8 characters long".to_owned(),
        ),
        (
            AccountStoreError::AlreadyInitialized.to_string(),
            "multi-user accounts are already initialized".to_owned(),
        ),
        (
            AccountStoreError::UnsupportedVersion.to_string(),
            "account store version is not supported".to_owned(),
        ),
        (
            AccountStoreError::Malformed.to_string(),
            "account store file is malformed".to_owned(),
        ),
        (
            inconsistent(Inconsistency::InvalidAccountId),
            "account store is inconsistent: an account id is invalid".to_owned(),
        ),
        (
            inconsistent(Inconsistency::InvalidUsername),
            "account store is inconsistent: an account username is invalid".to_owned(),
        ),
        (
            inconsistent(Inconsistency::InvalidPasswordVerifier),
            "account store is inconsistent: an account password verifier is invalid".to_owned(),
        ),
        (
            inconsistent(Inconsistency::DuplicateAccountId),
            "account store is inconsistent: account ids are not unique".to_owned(),
        ),
        (
            inconsistent(Inconsistency::DuplicateUsername),
            "account store is inconsistent: account usernames are not unique".to_owned(),
        ),
        (
            inconsistent(Inconsistency::MissingOwner),
            "account store is inconsistent: the owner account is missing".to_owned(),
        ),
        (
            inconsistent(Inconsistency::UnknownOwner),
            "account store is inconsistent: the owner account does not exist".to_owned(),
        ),
        (
            inconsistent(Inconsistency::OwnerNotAdmin),
            "account store is inconsistent: the owner account is not an admin".to_owned(),
        ),
        (
            AccountStoreError::Storage(StorageError(StoreFileError::Locking(kind))).to_string(),
            format!("account store lock is unavailable: {kind}"),
        ),
        (
            AccountStoreError::Unsynced(kind).to_string(),
            format!("account store update was published but not synced: {kind}"),
        ),
    ];
    for (actual, expected) in cases {
        assert_eq!(actual, expected);
    }
}
