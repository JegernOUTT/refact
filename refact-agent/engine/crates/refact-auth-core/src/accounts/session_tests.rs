use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;

use argon2::{Algorithm, Argon2, Params, PasswordHasher, Version};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::{encode, load, NewAdmin};
use crate::store_file::StoreFileError;
use crate::{
    verify_password, AccountId, AccountRole, AccountState, AccountStore, AccountStoreError,
    AccountSummary, Inconsistency, MultiUserMode, NewSession, PasswordError, SignInError, SignOut,
    StorageError, UsernameError,
};

const FILE: &str = "multiuser.json";
const LOCK: &str = "multiuser.json.lock";
const PASSWORD: &str = "correct horse battery staple";
const BOB_PASSWORD: &str = "bob's own passphrase";
const ALICE_ID: &str = "0123456789abcdef0123456789abcdef";
const BOB_ID: &str = "fedcba9876543210fedcba9876543210";
const CAROL_ID: &str = "00000000000000000000000000000000";
const KNOWN_TOKEN: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const KNOWN_DIGEST: &str = "2a8abfa8cb9906290437854193ca6bca41d4d4e26d1d454bd66a35158095e737";
const ALICE_LAPTOP: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const ALICE_PHONE: &str = "a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2";
const BOB_LAPTOP: &str = "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1";
const FIXTURE_TOKENS: [&str; 3] = [ALICE_LAPTOP, ALICE_PHONE, BOB_LAPTOP];
const ALICE: (&str, &str, AccountRole) = (ALICE_ID, "Alice", AccountRole::Admin);
const BOB: (&str, &str, AccountRole) = (BOB_ID, "Bob", AccountRole::User);

type Member = (String, String, AccountRole);

#[derive(Debug, PartialEq)]
struct Seen {
    mode: MultiUserMode,
    owner: Option<String>,
    accounts: Vec<Member>,
    account: Option<Member>,
}

fn verifier(password: &str, salt: &[u8]) -> String {
    let params = Params::new(
        Params::MIN_M_COST,
        Params::MIN_T_COST,
        Params::MIN_P_COST,
        None,
    )
    .expect("minimum argon2 parameters are valid");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_with_salt(password.as_bytes(), salt)
        .expect("fixture verifier is computable")
        .to_string()
}

fn account(id: &str, username: &str, role: &str, verifier: &str) -> Value {
    json!({"id": id, "username": username, "role": role, "password_hash": verifier})
}

fn alice() -> Value {
    account(
        ALICE_ID,
        "Alice",
        "admin",
        &verifier(PASSWORD, b"alice salt bytes"),
    )
}

fn bob() -> Value {
    account(
        BOB_ID,
        "Bob",
        "user",
        &verifier(BOB_PASSWORD, b"bob's salt bytes"),
    )
}

fn document(mode: &str) -> Value {
    json!({"version": 1, "mode": mode, "owner_account_id": ALICE_ID, "accounts": [alice(), bob()]})
}

fn legacy() -> Value {
    document("on")
}

fn record(account_id: &str, digest: &str) -> Value {
    json!({"account_id": account_id, "token_sha256": digest})
}

fn edited(mut document: Value, edit: impl FnOnce(&mut Value)) -> Value {
    edit(&mut document);
    document
}

fn with_sessions(document: Value, sessions: Value) -> Value {
    edited(document, |doc| doc["browser_sessions"] = sessions)
}

fn spliced(fields: &str) -> String {
    let legacy = legacy().to_string();
    format!("{},{fields}}}", &legacy[..legacy.len() - 1])
}

fn store_in(dir: &Path) -> AccountStore {
    AccountStore::new(dir.join(FILE)).expect("fixture store path is absolute")
}

fn written(content: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join(FILE), content).unwrap();
    dir
}

fn rewrite(dir: &Path, document: &Value) {
    fs::write(dir.join(FILE), document.to_string()).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn unchanged(dir: &Path, content: &str) -> bool {
    fs::read(dir.join(FILE)).unwrap() == content.as_bytes()
}

fn persisted(dir: &Path) -> Value {
    serde_json::from_slice(&fs::read(dir.join(FILE)).unwrap()).unwrap()
}

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn signed_in(store: &AccountStore, username: &str, password: &str) -> NewSession {
    store
        .sign_in(username, password)
        .unwrap_or_else(|error| panic!("signing in as {username:?} failed: {error:?}"))
}

fn denied(store: &AccountStore, username: &str, password: &str) -> SignInError {
    match store.sign_in(username, password) {
        Ok(session) => panic!("unexpectedly signed in as {:?}", session.account()),
        Err(error) => error,
    }
}

fn resolved(store: &AccountStore, token: &str) -> Option<AccountSummary> {
    store
        .session_account(token)
        .unwrap_or_else(|error| panic!("resolving a token failed: {error:?}"))
}

fn assert_summary(summary: &AccountSummary, id: &str, username: &str, role: AccountRole) {
    assert_eq!(summary.id().as_str(), id);
    assert_eq!(summary.username().as_str(), username);
    assert_eq!(summary.role(), role);
}

fn id(value: &str) -> AccountId {
    AccountId::parse(value).expect("fixture account ids are valid")
}

fn sessions_of(document: Value, sessions: &[(&str, &str)]) -> Value {
    let records = sessions
        .iter()
        .map(|(account_id, token)| record(account_id, &digest(token)))
        .collect();
    with_sessions(document, Value::Array(records))
}

fn three_sessions(document: Value) -> Value {
    sessions_of(
        document,
        &[
            (ALICE_ID, ALICE_LAPTOP),
            (ALICE_ID, ALICE_PHONE),
            (BOB_ID, BOB_LAPTOP),
        ],
    )
}

fn lock_is_held(dir: &Path) -> bool {
    let file = match fs::File::options()
        .read(true)
        .write(true)
        .open(dir.join(LOCK))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(error) => panic!("the store lock cannot be opened: {error:?}"),
    };
    let mut lock = fd_lock::RwLock::new(file);
    match lock.try_write().map(drop).map_err(|error| error.kind()) {
        Ok(()) => false,
        Err(io::ErrorKind::WouldBlock) => true,
        Err(kind) => panic!("the store lock cannot be probed: {kind:?}"),
    }
}

fn assert_holders(dir: &Path, expected: [Option<&str>; 3]) {
    let reopened = store_in(dir);
    for (index, (token, expected)) in FIXTURE_TOKENS.into_iter().zip(expected).enumerate() {
        let holder = resolved(&reopened, token).map(|account| account.id().as_str().to_owned());
        assert_eq!(holder.as_deref(), expected, "fixture session {index}");
    }
}

fn assert_refused_without_change(case: &str, content: &str, expected: AccountStoreError) {
    let dir = written(content);
    let store = store_in(dir.path());
    assert_eq!(store.state().err(), Some(expected), "{case}");
    for (username, password) in [("Alice", PASSWORD), ("Nobody", PASSWORD), ("", "")] {
        assert_eq!(
            store.sign_in(username, password).err(),
            Some(SignInError::Store(expected)),
            "{case}: {username:?}"
        );
    }
    assert_eq!(
        store.session_account(KNOWN_TOKEN).err(),
        Some(expected),
        "{case}"
    );
    assert_eq!(names(dir.path()), [FILE], "{case}");
    assert!(
        unchanged(dir.path(), content),
        "{case}: the refused document was changed"
    );
}

fn snapshot(store: &AccountStore, token: Option<&str>) -> (AccountState, Option<AccountSummary>) {
    store
        .state_with_session(token)
        .unwrap_or_else(|error| panic!("reading the state with a session failed: {error:?}"))
}

fn member(account: &AccountSummary) -> Member {
    (
        account.id().as_str().to_owned(),
        account.username().as_str().to_owned(),
        account.role(),
    )
}

fn seen((state, account): &(AccountState, Option<AccountSummary>)) -> Seen {
    Seen {
        mode: state.mode(),
        owner: state.owner().map(|owner| owner.as_str().to_owned()),
        accounts: state.accounts().iter().map(member).collect(),
        account: account.as_ref().map(member),
    }
}

fn view(mode: MultiUserMode, accounts: &[(&str, &str, AccountRole)], holder: Option<&str>) -> Seen {
    let accounts: Vec<Member> = accounts
        .iter()
        .map(|&(id, username, role)| (id.to_owned(), username.to_owned(), role))
        .collect();
    let account = holder.map(|holder| {
        accounts
            .iter()
            .find(|(id, _, _)| id == holder)
            .cloned()
            .expect("the session holder is a listed account")
    });
    Seen {
        mode,
        owner: Some(ALICE_ID.to_owned()),
        accounts,
        account,
    }
}

type Initialized = (AccountSummary, Option<String>);

fn bootstrapped(store: &AccountStore, username: &str, password: &str) -> NewSession {
    store
        .bootstrap_first_admin_session(username, password)
        .unwrap_or_else(|error| {
            panic!("bootstrapping {username:?} with a session failed: {error:?}")
        })
}

fn bootstrap_refused(store: &AccountStore, username: &str, password: &str) -> SignInError {
    let before = publications(store).len();
    let error = match store.bootstrap_first_admin_session(username, password) {
        Ok(session) => panic!("unexpectedly bootstrapped {:?}", session.account()),
        Err(error) => error,
    };
    assert_eq!(
        publications(store).len(),
        before,
        "a refused bootstrap requested a publication"
    );
    error
}

fn publications(store: &AccountStore) -> Vec<Value> {
    store
        .publications
        .lock()
        .expect("the publication record is intact")
        .clone()
}

fn assert_owner_with_sessions(dir: &Path, owner: &AccountSummary, password: &str, tokens: &[&str]) {
    let document = persisted(dir);
    let id = owner.id().as_str();
    let verifier = document["accounts"][0]["password_hash"]
        .as_str()
        .expect("the owner has a stored verifier")
        .to_owned();
    assert!(
        verifier.starts_with("$argon2id$v=19$"),
        "the owner verifier is not argon2id"
    );
    assert!(
        verify_password(password, &verifier) == Ok(true),
        "the owner verifier does not verify the password"
    );
    let mut expected = json!({
        "version": 1,
        "mode": "on",
        "owner_account_id": id,
        "accounts": [account(id, owner.username().as_str(), "admin", &verifier)],
    });
    if !tokens.is_empty() {
        expected["browser_sessions"] = tokens
            .iter()
            .map(|token| record(id, &digest(token)))
            .collect();
    }
    assert!(
        document == expected,
        "the persisted store is not exactly the owner with {} session(s)",
        tokens.len()
    );
    let bytes = fs::read_to_string(dir.join(FILE)).unwrap();
    assert!(!bytes.contains(password), "the password was persisted");
    for token in tokens {
        assert!(!bytes.contains(token), "a raw session token was persisted");
    }
}

fn race_first_admin(with_sessions: &[bool]) {
    let password = |attempt: usize| format!("password number {attempt}");
    let dir = TempDir::new().unwrap();
    let barrier = Arc::new(Barrier::new(with_sessions.len()));
    let stores: Vec<Arc<AccountStore>> = with_sessions
        .iter()
        .map(|_| Arc::new(store_in(dir.path())))
        .collect();
    let attempts: Vec<_> = with_sessions
        .iter()
        .copied()
        .zip(&stores)
        .enumerate()
        .map(|(attempt, (with_session, store))| {
            let store = Arc::clone(store);
            let barrier = Arc::clone(&barrier);
            let password = password(attempt);
            thread::spawn(move || -> Result<Initialized, SignInError> {
                let admin = NewAdmin::prepare(&format!("admin_{attempt}"), &password);
                barrier.wait();
                let admin = admin?;
                if with_session {
                    let login = store.create_first_admin_session(admin)?;
                    Ok((
                        login.account().clone(),
                        Some(login.token().as_str().to_owned()),
                    ))
                } else {
                    Ok((store.create_first_admin(admin)?, None))
                }
            })
        })
        .collect();
    let results: Vec<Result<Initialized, SignInError>> = attempts
        .into_iter()
        .map(|attempt| attempt.join().expect("an initializer panicked"))
        .collect();
    let winners: Vec<usize> = (0..results.len())
        .filter(|&attempt| results[attempt].is_ok())
        .collect();
    assert_eq!(winners.len(), 1, "{with_sessions:?}: winners {winners:?}");
    let winner = winners[0];
    for (attempt, result) in results.iter().enumerate() {
        if attempt != winner {
            assert_eq!(
                result.as_ref().err(),
                Some(&SignInError::Store(AccountStoreError::AlreadyInitialized)),
                "{with_sessions:?}: attempt {attempt}"
            );
        }
    }
    let requests: Vec<usize> = stores
        .iter()
        .map(|store| publications(store).len())
        .collect();
    let expected: Vec<usize> = (0..stores.len())
        .map(|attempt| usize::from(attempt == winner))
        .collect();
    assert_eq!(
        requests, expected,
        "{with_sessions:?}: publication requests per initializer"
    );
    let (owner, token) = results[winner].as_ref().unwrap();
    assert_eq!(owner.username().as_str(), format!("admin_{winner}"));
    assert_eq!(token.is_some(), with_sessions[winner]);
    let tokens: Vec<&str> = token.iter().map(String::as_str).collect();
    assert_owner_with_sessions(dir.path(), owner, &password(winner), &tokens);
    let reopened = store_in(dir.path());
    assert_eq!(reopened.state().unwrap().owner(), Some(owner.id()));
    if let Some(token) = token {
        let account = resolved(&reopened, token).expect("the winning session resolves");
        assert_eq!(member(&account), member(owner));
    }
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn bootstrapped_admin_signs_in_and_the_token_resolves_after_reopening() {
    let dir = TempDir::new().unwrap();
    let admin = store_in(dir.path())
        .bootstrap_first_admin("Alice.Admin", PASSWORD)
        .expect("the first admin is created");
    let id = admin.id().as_str();
    let login = signed_in(&store_in(dir.path()), "alice.admin", PASSWORD);
    let token = login.token().as_str();
    assert_eq!(token.len(), 64);
    assert!(
        token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "the token is not lowercase hex"
    );
    assert_summary(login.account(), id, "Alice.Admin", AccountRole::Admin);

    let reopened = store_in(dir.path());
    let account = resolved(&reopened, token).expect("the token resolves after reopening");
    assert_summary(&account, id, "Alice.Admin", AccountRole::Admin);
    let state = reopened.state().expect("the store still loads");
    assert_eq!(state.mode(), MultiUserMode::On);
    assert_eq!(state.owner(), Some(admin.id()));
    assert_eq!(state.accounts().len(), 1);
    assert!(
        persisted(dir.path())["browser_sessions"] == json!([record(id, &digest(token))]),
        "the store does not hold exactly the token digest"
    );
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn an_old_v1_document_reopens_unchanged_then_takes_a_first_login() {
    let content = legacy().to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    let state = store.state().expect("the legacy document loads");
    assert_eq!(state.mode(), MultiUserMode::On);
    assert_eq!(state.accounts().len(), 2);
    assert!(resolved(&store, KNOWN_TOKEN).is_none());
    assert!(
        unchanged(dir.path(), &content),
        "reading rewrote the legacy document"
    );
    assert_eq!(names(dir.path()), [FILE]);

    let login = signed_in(&store_in(dir.path()), "Bob", BOB_PASSWORD);
    let token = login.token().as_str();
    assert_summary(login.account(), BOB_ID, "Bob", AccountRole::User);
    assert!(
        persisted(dir.path()) == with_sessions(legacy(), json!([record(BOB_ID, &digest(token))])),
        "the first login changed more than the session list"
    );
    let account = resolved(&store_in(dir.path()), token).expect("the first login resolves");
    assert_summary(&account, BOB_ID, "Bob", AccountRole::User);
}

#[test]
fn logins_by_case_folded_name_get_distinct_tokens_and_store_only_digests() {
    let dir = written(&legacy().to_string());
    let logins = [
        (
            signed_in(&store_in(dir.path()), "alice", PASSWORD),
            ALICE_ID,
        ),
        (
            signed_in(&store_in(dir.path()), "ALICE", PASSWORD),
            ALICE_ID,
        ),
        (
            signed_in(&store_in(dir.path()), "bOB", BOB_PASSWORD),
            BOB_ID,
        ),
    ];
    let tokens: HashSet<&str> = logins
        .iter()
        .map(|(login, _)| login.token().as_str())
        .collect();
    assert_eq!(tokens.len(), logins.len());

    let raw = fs::read_to_string(dir.path().join(FILE)).unwrap();
    for token in &tokens {
        assert!(!raw.contains(token), "a bearer token was persisted");
    }
    for password in [PASSWORD, BOB_PASSWORD] {
        assert!(!raw.contains(password), "a password was persisted");
    }
    let records = logins
        .iter()
        .map(|(login, id)| record(id, &digest(login.token().as_str())))
        .collect();
    assert!(
        persisted(dir.path()) == with_sessions(legacy(), Value::Array(records)),
        "the store is not the legacy document plus one digest record per login"
    );

    let reopened = store_in(dir.path());
    for (login, id) in &logins {
        let account = resolved(&reopened, login.token().as_str()).expect("every login resolves");
        assert_eq!(account.id().as_str(), *id);
        assert_eq!(
            account.username().as_str(),
            login.account().username().as_str()
        );
    }
}

#[test]
fn only_the_exact_token_text_resolves_its_sha256_record() {
    let other = "another bearer token value";
    let content = with_sessions(
        legacy(),
        json!([record(BOB_ID, KNOWN_DIGEST), record(BOB_ID, &digest(other))]),
    )
    .to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    for token in [KNOWN_TOKEN, other] {
        let account = resolved(&store, token).expect("a stored token resolves");
        assert_summary(&account, BOB_ID, "Bob", AccountRole::User);
    }
    let near_misses = [
        KNOWN_DIGEST.to_owned(),
        KNOWN_TOKEN.to_uppercase(),
        KNOWN_TOKEN[1..].to_owned(),
        format!("{KNOWN_TOKEN} "),
        format!("{KNOWN_TOKEN}0"),
        String::new(),
        BOB_ID.to_owned(),
    ];
    for (index, token) in near_misses.iter().enumerate() {
        assert!(
            resolved(&store, token).is_none(),
            "near miss {index} resolved"
        );
    }
    assert!(
        unchanged(dir.path(), &content),
        "a lookup changed the store"
    );
    assert_eq!(names(dir.path()), [FILE]);
}

#[test]
fn rejected_logins_share_one_denial_and_leave_a_legacy_document_byte_identical() {
    let content = legacy().to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    let attempts = [
        ("Alice", BOB_PASSWORD),
        ("Alice", ""),
        ("Alice", "correct horse battery stapl"),
        ("Alice", "Correct horse battery staple"),
        ("Alice", "correct horse battery staple "),
        ("Bob", PASSWORD),
        ("Carol", PASSWORD),
        ("", PASSWORD),
        ("a", PASSWORD),
        ("-alice", PASSWORD),
        ("Alice ", PASSWORD),
        ("alice smith", PASSWORD),
        ("Owner", PASSWORD),
        ("chat-42", PASSWORD),
    ];
    for (index, (username, password)) in attempts.into_iter().enumerate() {
        assert_eq!(
            denied(&store, username, password),
            SignInError::Denied,
            "attempt {index}"
        );
    }
    assert!(
        unchanged(dir.path(), &content),
        "a rejected login changed the legacy document"
    );
    assert_eq!(names(dir.path()), [FILE]);

    let login = signed_in(&store, "Alice", PASSWORD);
    assert_summary(login.account(), ALICE_ID, "Alice", AccountRole::Admin);
}

#[test]
fn disabled_and_absent_stores_neither_issue_nor_resolve_sessions() {
    let absent = TempDir::new().unwrap();
    let store = store_in(absent.path());
    assert_eq!(denied(&store, "Alice", PASSWORD), SignInError::Denied);
    assert!(resolved(&store, KNOWN_TOKEN).is_none());
    assert!(names(absent.path()).is_empty());

    let with_known_session = |mode: &str| {
        with_sessions(document(mode), json!([record(ALICE_ID, KNOWN_DIGEST)])).to_string()
    };
    let empty =
        json!({"version": 1, "mode": "off", "owner_account_id": null, "accounts": []}).to_string();
    for content in [empty, with_known_session("off")] {
        let dir = written(&content);
        let store = store_in(dir.path());
        assert_eq!(
            store.state().map(|state| state.mode()),
            Ok(MultiUserMode::Off)
        );
        for (username, password) in [("Alice", PASSWORD), ("Bob", BOB_PASSWORD)] {
            assert_eq!(
                denied(&store, username, password),
                SignInError::Denied,
                "{username}"
            );
        }
        assert!(resolved(&store, KNOWN_TOKEN).is_none());
        assert!(
            unchanged(dir.path(), &content),
            "a disabled store was changed"
        );
        assert_eq!(names(dir.path()), [FILE]);
    }

    let dir = written(&with_known_session("on"));
    let store = store_in(dir.path());
    let account = resolved(&store, KNOWN_TOKEN).expect("the session resolves once enabled");
    assert_summary(&account, ALICE_ID, "Alice", AccountRole::Admin);
    signed_in(&store, "Bob", BOB_PASSWORD);
}

#[test]
fn a_verified_password_is_rechecked_under_the_lock_before_a_session_is_minted() {
    let stale: [(&str, &str, &str, fn(&mut Value)); 8] = [
        ("mode turned off", "Alice", PASSWORD, |doc| {
            doc["mode"] = json!("off")
        }),
        ("password changed", "Alice", PASSWORD, |doc| {
            doc["accounts"][0]["password_hash"] = json!(verifier(BOB_PASSWORD, b"alice salt bytes"))
        }),
        ("same password re-hashed", "Alice", PASSWORD, |doc| {
            doc["accounts"][0]["password_hash"] = json!(verifier(PASSWORD, b"a brand new salt"))
        }),
        ("account renamed", "Alice", PASSWORD, |doc| {
            doc["accounts"][0]["username"] = json!("Alicia")
        }),
        ("display name changed", "Alice", PASSWORD, |doc| {
            doc["accounts"][0]["username"] = json!("ALICE")
        }),
        ("name moved to another account", "Alice", PASSWORD, |doc| {
            doc["accounts"][0]["id"] = json!(CAROL_ID);
            doc["owner_account_id"] = json!(CAROL_ID);
        }),
        ("role changed", "Bob", BOB_PASSWORD, |doc| {
            doc["accounts"][1]["role"] = json!("admin")
        }),
        ("account removed", "Bob", BOB_PASSWORD, |doc| {
            doc["accounts"].as_array_mut().unwrap().remove(1);
        }),
    ];
    for (case, username, password, edit) in stale {
        let dir = written(&legacy().to_string());
        let store = store_in(dir.path());
        let verified = store
            .verify_sign_in(username, password)
            .unwrap_or_else(|error| panic!("{case}: verification failed: {error:?}"));
        let content = edited(legacy(), edit).to_string();
        fs::write(dir.path().join(FILE), &content).unwrap();
        assert_eq!(
            store.open_session(verified).err(),
            Some(SignInError::Denied),
            "{case}"
        );
        assert!(
            unchanged(dir.path(), &content),
            "{case}: the stale login changed the store"
        );
    }
}

#[test]
fn unrelated_changes_between_verification_and_commit_keep_the_login() {
    let unrelated: [(&str, &str, &str, fn(&mut Value)); 4] = [
        ("nothing changed", "Alice", PASSWORD, |_| {}),
        ("another account changed role", "Alice", PASSWORD, |doc| {
            doc["accounts"][1]["role"] = json!("admin")
        }),
        ("another account was added", "Bob", BOB_PASSWORD, |doc| {
            let carol = verifier("carol's passphrase", b"carol salt bytes");
            let carol = account(CAROL_ID, "Carol", "user", &carol);
            doc["accounts"].as_array_mut().unwrap().push(carol);
        }),
        (
            "another login committed first",
            "Bob",
            BOB_PASSWORD,
            |doc| doc["browser_sessions"] = json!([record(ALICE_ID, KNOWN_DIGEST)]),
        ),
    ];
    for (case, username, password, edit) in unrelated {
        let dir = written(&legacy().to_string());
        let store = store_in(dir.path());
        let verified = store
            .verify_sign_in(username, password)
            .unwrap_or_else(|error| panic!("{case}: verification failed: {error:?}"));
        let changed = edited(legacy(), edit);
        rewrite(dir.path(), &changed);
        let login = store
            .open_session(verified)
            .unwrap_or_else(|error| panic!("{case}: {error:?}"));
        assert_eq!(login.account().username().as_str(), username, "{case}");
        let mut sessions = changed["browser_sessions"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        sessions.push(record(
            login.account().id().as_str(),
            &digest(login.token().as_str()),
        ));
        assert!(
            persisted(dir.path()) == with_sessions(changed, Value::Array(sessions)),
            "{case}: the commit lost or changed data"
        );
    }
}

#[test]
fn concurrent_logins_each_persist_their_own_session() {
    const ATTEMPTS: usize = 4;
    let dir = written(&legacy().to_string());
    let barrier = Arc::new(Barrier::new(ATTEMPTS));
    let attempts: Vec<_> = (0..ATTEMPTS)
        .map(|attempt| {
            let store = store_in(dir.path());
            let barrier = Arc::clone(&barrier);
            let (username, password) = [("Alice", PASSWORD), ("Bob", BOB_PASSWORD)][attempt % 2];
            thread::spawn(move || {
                let verified = store.verify_sign_in(username, password);
                barrier.wait();
                store.open_session(verified?)
            })
        })
        .collect();
    let logins: Vec<NewSession> = attempts
        .into_iter()
        .enumerate()
        .map(|(attempt, handle)| {
            handle
                .join()
                .unwrap()
                .unwrap_or_else(|error| panic!("attempt {attempt}: {error:?}"))
        })
        .collect();

    let issued: HashSet<String> = logins
        .iter()
        .map(|login| digest(login.token().as_str()))
        .collect();
    assert_eq!(issued.len(), ATTEMPTS);
    let records = persisted(dir.path())["browser_sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let stored: HashSet<String> = records
        .iter()
        .map(|record| record["token_sha256"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(records.len(), ATTEMPTS);
    assert!(stored == issued, "a concurrent login was lost");
    let reopened = store_in(dir.path());
    for login in &logins {
        let account =
            resolved(&reopened, login.token().as_str()).expect("every concurrent login resolves");
        assert_eq!(account.id(), login.account().id());
    }
}

#[test]
fn lookup_reads_the_current_account_from_disk_every_time() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let login = signed_in(&store, "Bob", BOB_PASSWORD);
    let token = login.token().as_str();
    let renamed = edited(persisted(dir.path()), |doc| {
        doc["accounts"][1]["username"] = json!("BOB");
        doc["accounts"][1]["role"] = json!("admin");
    });
    rewrite(dir.path(), &renamed);
    let account = resolved(&store, token).expect("the session follows the current account");
    assert_summary(&account, BOB_ID, "BOB", AccountRole::Admin);

    rewrite(
        dir.path(),
        &edited(renamed.clone(), |doc| doc["mode"] = json!("off")),
    );
    assert!(
        resolved(&store, token).is_none(),
        "a disabled store resolved a session"
    );
    rewrite(
        dir.path(),
        &edited(renamed.clone(), |doc| {
            doc.as_object_mut().unwrap().remove("browser_sessions");
        }),
    );
    assert!(
        resolved(&store, token).is_none(),
        "a removed session still resolved"
    );
    rewrite(dir.path(), &renamed);
    assert!(
        resolved(&store, token).is_some(),
        "the restored session did not resolve"
    );
}

#[test]
fn store_problems_stay_errors_instead_of_denials() {
    let cases = [
        (
            "truncated",
            "{\"version\":1".to_owned(),
            AccountStoreError::Malformed,
        ),
        (
            "legacy sessions key",
            edited(legacy(), |doc| doc["sessions"] = json!([])).to_string(),
            AccountStoreError::Malformed,
        ),
        (
            "unsupported version",
            edited(legacy(), |doc| doc["version"] = json!(2)).to_string(),
            AccountStoreError::UnsupportedVersion,
        ),
        (
            "plaintext verifier",
            edited(legacy(), |doc| {
                doc["accounts"][0]["password_hash"] = json!(PASSWORD)
            })
            .to_string(),
            AccountStoreError::Inconsistent(Inconsistency::InvalidPasswordVerifier),
        ),
        (
            "missing owner",
            edited(legacy(), |doc| doc["owner_account_id"] = Value::Null).to_string(),
            AccountStoreError::Inconsistent(Inconsistency::MissingOwner),
        ),
    ];
    for (case, content, expected) in cases {
        assert_refused_without_change(case, &content, expected);
    }

    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(FILE)).unwrap();
    let store = store_in(dir.path());
    let unreadable = |error: AccountStoreError| {
        matches!(
            error,
            AccountStoreError::Storage(StorageError(StoreFileError::Unreadable(_)))
        )
    };
    match store.sign_in("Alice", PASSWORD) {
        Err(SignInError::Store(error)) => assert!(unreadable(error), "{error:?}"),
        other => panic!("expected a storage error, got {:?}", other.err()),
    }
    let lookup = store.session_account(KNOWN_TOKEN).err();
    assert!(lookup.is_some_and(unreadable), "{lookup:?}");
    assert!(dir.path().join(FILE).is_dir());
}

#[test]
fn session_records_are_validated_with_the_document_and_refusals_keep_bytes() {
    let sessions = |records: Value| with_sessions(legacy(), records).to_string();
    let inconsistent = [
        (
            json!([record(&ALICE_ID.to_uppercase(), KNOWN_DIGEST)]),
            Inconsistency::InvalidAccountId,
        ),
        (
            json!([record(&ALICE_ID[1..], KNOWN_DIGEST)]),
            Inconsistency::InvalidAccountId,
        ),
        (
            json!([record("", KNOWN_DIGEST)]),
            Inconsistency::InvalidAccountId,
        ),
        (
            json!([record(CAROL_ID, KNOWN_DIGEST)]),
            Inconsistency::UnknownSessionAccount,
        ),
        (
            json!([record(ALICE_ID, "")]),
            Inconsistency::InvalidSessionDigest,
        ),
        (
            json!([record(ALICE_ID, &KNOWN_DIGEST[1..])]),
            Inconsistency::InvalidSessionDigest,
        ),
        (
            json!([record(ALICE_ID, &format!("{KNOWN_DIGEST}0"))]),
            Inconsistency::InvalidSessionDigest,
        ),
        (
            json!([record(ALICE_ID, &KNOWN_DIGEST.to_uppercase())]),
            Inconsistency::InvalidSessionDigest,
        ),
        (
            json!([record(ALICE_ID, &KNOWN_DIGEST.replace('a', "g"))]),
            Inconsistency::InvalidSessionDigest,
        ),
        (
            json!([
                record(ALICE_ID, KNOWN_DIGEST),
                record(ALICE_ID, KNOWN_DIGEST)
            ]),
            Inconsistency::DuplicateSessionDigest,
        ),
        (
            json!([record(ALICE_ID, KNOWN_DIGEST), record(BOB_ID, KNOWN_DIGEST)]),
            Inconsistency::DuplicateSessionDigest,
        ),
    ];
    for (index, (records, problem)) in inconsistent.into_iter().enumerate() {
        assert_refused_without_change(
            &format!("inconsistent session {index}"),
            &sessions(records),
            AccountStoreError::Inconsistent(problem),
        );
    }

    let malformed = [
        sessions(json!({})),
        sessions(Value::Null),
        sessions(json!([KNOWN_DIGEST])),
        sessions(json!([{"account_id": ALICE_ID}])),
        sessions(json!([{"token_sha256": KNOWN_DIGEST}])),
        sessions(json!([{"account_id": ALICE_ID, "token_sha256": 7}])),
        sessions(
            json!([{"account_id": ALICE_ID, "token_sha256": KNOWN_DIGEST, "token": KNOWN_TOKEN}]),
        ),
        sessions(json!([{"account_id": ALICE_ID, "token_sha256": KNOWN_DIGEST, "expires_at": 0}])),
        spliced(&format!(
            r#""browser_sessions":[{{"account_id":"{BOB_ID}","account_id":"{ALICE_ID}","token_sha256":"{KNOWN_DIGEST}"}}]"#
        )),
        spliced(&format!(
            r#""browser_sessions":[{{"account_id":"{ALICE_ID}","token_sha256":"{KNOWN_DIGEST}","token_sha256":"{KNOWN_DIGEST}"}}]"#
        )),
        spliced(&format!(
            r#""browser_sessions":[],"browser_sessions":[{{"account_id":"{ALICE_ID}","token_sha256":"{KNOWN_DIGEST}"}}]"#
        )),
    ];
    for (index, content) in malformed.iter().enumerate() {
        assert_refused_without_change(
            &format!("malformed sessions {index}"),
            content,
            AccountStoreError::Malformed,
        );
    }
}

#[test]
fn session_values_and_errors_reveal_no_secrets() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    store
        .bootstrap_first_admin("Alice", PASSWORD)
        .expect("the first admin is created");
    let login = signed_in(&store, "Alice", PASSWORD);
    let token = login.token().as_str();
    let stored_digest = digest(token);
    let verifier = persisted(dir.path())["accounts"][0]["password_hash"]
        .as_str()
        .expect("a stored verifier")
        .to_owned();
    let denial = denied(&store, "Alice", "not the password");
    let rendered = [
        format!("{login:?}"),
        format!("{:?}", login.token()),
        format!("{:?}", resolved(&store, token)),
        format!("{:?}", store.state()),
        format!("{denial:?}"),
        denial.to_string(),
    ];
    let secrets = [
        token,
        stored_digest.as_str(),
        PASSWORD,
        verifier.as_str(),
        "argon2",
        "password_hash",
        "token_sha256",
    ];
    for (index, text) in rendered.iter().enumerate() {
        for secret in secrets {
            assert!(
                !text.contains(secret),
                "rendered value {index} reveals a secret"
            );
        }
    }
    assert_eq!(format!("{:?}", login.token()), "SessionToken(..)");
}

#[test]
fn sign_in_errors_describe_the_failure_and_keep_store_distinctions() {
    let inconsistent = |problem| AccountStoreError::Inconsistent(problem).to_string();
    let cases = [
        (
            SignInError::Denied.to_string(),
            "sign-in credentials were rejected",
        ),
        (
            SignInError::Randomness.to_string(),
            "secure randomness is unavailable",
        ),
        (
            SignInError::Store(AccountStoreError::Malformed).to_string(),
            "account store file is malformed",
        ),
        (
            inconsistent(Inconsistency::InvalidSessionDigest),
            "account store is inconsistent: a session token digest is invalid",
        ),
        (
            inconsistent(Inconsistency::DuplicateSessionDigest),
            "account store is inconsistent: session token digests are not unique",
        ),
        (
            inconsistent(Inconsistency::UnknownSessionAccount),
            "account store is inconsistent: a session account does not exist",
        ),
    ];
    for (rendered, expected) in cases {
        assert_eq!(rendered, expected);
    }

    let kind = io::ErrorKind::Other;
    assert_eq!(
        SignInError::from(StoreFileError::Corrupt),
        SignInError::Store(AccountStoreError::Malformed)
    );
    assert_eq!(
        SignInError::from(StoreFileError::Unsynced(kind)),
        SignInError::Store(AccountStoreError::Unsynced(kind))
    );
    for error in [
        StoreFileError::Locking(kind),
        StoreFileError::Writing(kind),
        StoreFileError::Publishing(kind),
    ] {
        assert_eq!(
            SignInError::from(error),
            SignInError::Store(AccountStoreError::Storage(StorageError(error)))
        );
    }
}

#[test]
fn signing_out_one_token_leaves_its_sibling_and_other_accounts_signed_in() {
    let dir = written(&three_sessions(legacy()).to_string());
    assert_eq!(
        store_in(dir.path()).sign_out(ALICE_LAPTOP),
        Ok(SignOut::Revoked)
    );

    assert_holders(dir.path(), [None, Some(ALICE_ID), Some(BOB_ID)]);
    assert!(
        persisted(dir.path())
            == sessions_of(legacy(), &[(ALICE_ID, ALICE_PHONE), (BOB_ID, BOB_LAPTOP)]),
        "signing out changed more than the revoked record"
    );
    let raw = fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert!(
        !raw.contains(&digest(ALICE_LAPTOP)),
        "the revoked digest is still stored"
    );
    for token in FIXTURE_TOKENS {
        assert!(!raw.contains(token), "a bearer token was persisted");
    }
}

#[test]
fn revoking_an_account_signs_out_its_remaining_sessions_only() {
    let dir = written(&three_sessions(legacy()).to_string());
    let store = store_in(dir.path());
    assert_eq!(store.sign_out(ALICE_LAPTOP), Ok(SignOut::Revoked));
    assert_eq!(store.revoke_account_sessions(&id(ALICE_ID)), Ok(1));

    assert_holders(dir.path(), [None, None, Some(BOB_ID)]);
    assert!(
        persisted(dir.path()) == sessions_of(legacy(), &[(BOB_ID, BOB_LAPTOP)]),
        "revoking Alice changed more than her sessions"
    );

    assert_eq!(store.revoke_account_sessions(&id(BOB_ID)), Ok(1));
    assert_holders(dir.path(), [None, None, None]);
    assert!(
        persisted(dir.path()) == legacy(),
        "revoking every session did not leave the original accounts document"
    );

    let login = signed_in(&store, "Alice", PASSWORD);
    let account = resolved(&store_in(dir.path()), login.token().as_str())
        .expect("a login after the revocation resolves");
    assert_summary(&account, ALICE_ID, "Alice", AccountRole::Admin);
    assert_holders(dir.path(), [None, None, None]);
}

#[test]
fn repeated_and_unknown_revocations_leave_the_store_untouched() {
    let absent = TempDir::new().unwrap();
    let store = store_in(absent.path());
    assert_eq!(store.sign_out(ALICE_LAPTOP), Ok(SignOut::AlreadyInvalid));
    assert_eq!(store.revoke_account_sessions(&id(ALICE_ID)), Ok(0));
    assert!(names(absent.path()).is_empty());

    let content = three_sessions(legacy()).to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    let stored_digest = digest(ALICE_LAPTOP);
    let uppercase = ALICE_LAPTOP.to_uppercase();
    let unknown = [
        KNOWN_TOKEN,
        stored_digest.as_str(),
        uppercase.as_str(),
        &ALICE_LAPTOP[1..],
        "",
        ALICE_ID,
    ];
    for (index, token) in unknown.into_iter().enumerate() {
        assert_eq!(
            store.sign_out(token),
            Ok(SignOut::AlreadyInvalid),
            "unknown token {index}"
        );
    }
    assert_eq!(store.revoke_account_sessions(&id(CAROL_ID)), Ok(0));
    assert!(
        unchanged(dir.path(), &content),
        "an unknown revocation changed the store"
    );
    assert_eq!(names(dir.path()), [FILE]);
    assert_holders(dir.path(), [Some(ALICE_ID), Some(ALICE_ID), Some(BOB_ID)]);

    assert_eq!(store.sign_out(ALICE_LAPTOP), Ok(SignOut::Revoked));
    assert_eq!(store.revoke_account_sessions(&id(BOB_ID)), Ok(1));
    let revoked = fs::read_to_string(dir.path().join(FILE)).unwrap();
    for token in [ALICE_LAPTOP, BOB_LAPTOP] {
        assert_eq!(store.sign_out(token), Ok(SignOut::AlreadyInvalid));
    }
    assert_eq!(store.revoke_account_sessions(&id(BOB_ID)), Ok(0));
    assert!(
        unchanged(dir.path(), &revoked),
        "a repeated revocation changed the store"
    );
    assert_holders(dir.path(), [None, Some(ALICE_ID), None]);
}

#[test]
fn sessions_revoked_while_the_store_is_off_stay_revoked_once_it_is_on() {
    let dir = written(&three_sessions(document("off")).to_string());
    let store = store_in(dir.path());
    assert_eq!(store.sign_out(ALICE_LAPTOP), Ok(SignOut::Revoked));
    assert_eq!(store.revoke_account_sessions(&id(BOB_ID)), Ok(1));
    assert!(
        persisted(dir.path()) == sessions_of(document("off"), &[(ALICE_ID, ALICE_PHONE)]),
        "revoking in a disabled store changed more than the revoked records"
    );
    assert_holders(dir.path(), [None, None, None]);

    rewrite(
        dir.path(),
        &edited(persisted(dir.path()), |doc| doc["mode"] = json!("on")),
    );
    assert_holders(dir.path(), [None, Some(ALICE_ID), None]);
}

#[test]
fn unusable_stores_are_errors_rather_than_already_invalid_tokens() {
    let cases = [
        (
            "truncated",
            "{\"version\":1".to_owned(),
            AccountStoreError::Malformed,
        ),
        (
            "legacy sessions key",
            edited(three_sessions(legacy()), |doc| doc["sessions"] = json!([])).to_string(),
            AccountStoreError::Malformed,
        ),
        (
            "unsupported version",
            edited(three_sessions(legacy()), |doc| doc["version"] = json!(2)).to_string(),
            AccountStoreError::UnsupportedVersion,
        ),
        (
            "duplicate digest",
            sessions_of(
                legacy(),
                &[(ALICE_ID, ALICE_LAPTOP), (BOB_ID, ALICE_LAPTOP)],
            )
            .to_string(),
            AccountStoreError::Inconsistent(Inconsistency::DuplicateSessionDigest),
        ),
        (
            "session of a removed account",
            sessions_of(
                legacy(),
                &[(ALICE_ID, ALICE_LAPTOP), (CAROL_ID, BOB_LAPTOP)],
            )
            .to_string(),
            AccountStoreError::Inconsistent(Inconsistency::UnknownSessionAccount),
        ),
    ];
    for (case, content, expected) in cases {
        let dir = written(&content);
        let store = store_in(dir.path());
        for token in [ALICE_LAPTOP, KNOWN_TOKEN] {
            assert_eq!(store.sign_out(token), Err(expected), "{case}");
        }
        for account in [ALICE_ID, CAROL_ID] {
            assert_eq!(
                store.revoke_account_sessions(&id(account)),
                Err(expected),
                "{case}"
            );
        }
        let rendered = format!("{expected:?} {expected}");
        for secret in [ALICE_LAPTOP, &digest(ALICE_LAPTOP), "token_sha256"] {
            assert!(
                !rendered.contains(secret),
                "{case}: the error reveals a secret"
            );
        }
        assert!(
            unchanged(dir.path(), &content),
            "{case}: the unusable store was changed"
        );
        assert_eq!(names(dir.path()), [FILE], "{case}");
    }

    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(FILE)).unwrap();
    let store = store_in(dir.path());
    let unreadable = |error: Option<AccountStoreError>| {
        matches!(
            error,
            Some(AccountStoreError::Storage(StorageError(
                StoreFileError::Unreadable(_)
            )))
        )
    };
    assert!(unreadable(store.sign_out(ALICE_LAPTOP).err()));
    assert!(unreadable(
        store.revoke_account_sessions(&id(ALICE_ID)).err()
    ));
    assert!(dir.path().join(FILE).is_dir());
}

#[test]
fn a_revocation_commits_against_the_store_found_under_the_lock() {
    let alice = id(ALICE_ID);

    let dir = written(&three_sessions(legacy()).to_string());
    let mut checks = 0;
    let mut late_login = None;
    let revoked = store_in(dir.path()).revoke(|document| {
        checks += 1;
        assert_eq!(lock_is_held(dir.path()), checks == 2, "check {checks}");
        if checks == 1 {
            late_login = Some(signed_in(&store_in(dir.path()), "Bob", BOB_PASSWORD));
        }
        document.remove_account_sessions(&alice)
    });
    assert_eq!(revoked, Ok(2));
    assert_eq!(checks, 2);
    let late_login = late_login.expect("the concurrent login ran");
    let late = late_login.token().as_str();
    assert!(
        persisted(dir.path()) == sessions_of(legacy(), &[(BOB_ID, BOB_LAPTOP), (BOB_ID, late)]),
        "the revocation lost a login committed before it took the lock"
    );
    assert_holders(dir.path(), [None, None, Some(BOB_ID)]);
    let account = resolved(&store_in(dir.path()), late).expect("the concurrent login resolves");
    assert_summary(&account, BOB_ID, "Bob", AccountRole::User);

    let dir = written(&three_sessions(legacy()).to_string());
    let committed = sessions_of(legacy(), &[(BOB_ID, BOB_LAPTOP)]).to_string();
    let mut checks = 0;
    let revoked = store_in(dir.path()).revoke(|document| {
        checks += 1;
        assert_eq!(lock_is_held(dir.path()), checks == 2, "check {checks}");
        if checks == 1 {
            fs::write(dir.path().join(FILE), &committed).unwrap();
        }
        document.remove_account_sessions(&alice)
    });
    assert_eq!(revoked, Ok(0));
    assert_eq!(checks, 2);
    assert!(
        unchanged(dir.path(), &committed),
        "a revocation with nothing left to remove published again"
    );
    assert_holders(dir.path(), [None, None, Some(BOB_ID)]);
}

#[test]
fn store_failures_under_the_lock_are_reported_instead_of_a_revocation() {
    let alice = id(ALICE_ID);
    let truncated = "{\"version\":1";

    let dir = written(&three_sessions(legacy()).to_string());
    let mut checks = 0;
    let revoked = store_in(dir.path()).revoke(|document| {
        checks += 1;
        assert!(!lock_is_held(dir.path()), "check {checks}");
        if checks == 1 {
            fs::write(dir.path().join(FILE), truncated).unwrap();
        }
        document.remove_account_sessions(&alice)
    });
    assert_eq!(revoked, Err(AccountStoreError::Malformed));
    assert_eq!(checks, 1);
    assert!(
        unchanged(dir.path(), truncated),
        "the corrupted store was overwritten"
    );

    let dir = written(&three_sessions(legacy()).to_string());
    let mut checks = 0;
    let revoked = store_in(dir.path()).revoke(|document| {
        checks += 1;
        assert_eq!(lock_is_held(dir.path()), checks == 2, "check {checks}");
        if checks == 2 {
            fs::remove_file(dir.path().join(FILE)).unwrap();
            fs::create_dir(dir.path().join(FILE)).unwrap();
        }
        document.remove_account_sessions(&alice)
    });
    assert!(
        matches!(
            revoked,
            Err(AccountStoreError::Storage(StorageError(
                StoreFileError::Publishing(_)
            )))
        ),
        "{revoked:?}"
    );
    assert_eq!(checks, 2);
    assert!(dir.path().join(FILE).is_dir());
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn concurrent_sign_ins_and_revocations_all_take_effect() {
    const WORKERS: usize = 4;
    let dir = written(&three_sessions(legacy()).to_string());
    let barrier = Arc::new(Barrier::new(WORKERS));
    let workers: Vec<_> = (0..WORKERS)
        .map(|worker| {
            let store = store_in(dir.path());
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                match worker {
                    0 => {
                        assert_eq!(store.sign_out(ALICE_LAPTOP), Ok(SignOut::Revoked));
                        None
                    }
                    1 => {
                        assert_eq!(store.revoke_account_sessions(&id(BOB_ID)), Ok(1));
                        None
                    }
                    _ => Some(signed_in(&store, "Alice", PASSWORD)),
                }
            })
        })
        .collect();
    let logins: Vec<NewSession> = workers
        .into_iter()
        .filter_map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(logins.len(), WORKERS - 2);

    assert_holders(dir.path(), [None, Some(ALICE_ID), None]);
    let reopened = store_in(dir.path());
    for login in &logins {
        let account =
            resolved(&reopened, login.token().as_str()).expect("every concurrent login resolves");
        assert_eq!(account.id().as_str(), ALICE_ID);
    }
    let mut expected = vec![digest(ALICE_PHONE)];
    expected.extend(logins.iter().map(|login| digest(login.token().as_str())));
    expected.sort();
    let records = persisted(dir.path())["browser_sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        records
            .iter()
            .all(|record| record["account_id"] == ALICE_ID),
        "a revoked account kept a session"
    );
    let mut stored: Vec<String> = records
        .iter()
        .map(|record| record["token_sha256"].as_str().unwrap().to_owned())
        .collect();
    stored.sort();
    assert!(
        stored == expected,
        "a concurrent sign-in or revocation was lost"
    );
}

#[test]
fn account_removal_can_drop_the_accounts_sessions_in_its_own_transaction() {
    let content = three_sessions(legacy()).to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    let bob = id(BOB_ID);
    let remove_bob = |drop_sessions: bool| {
        store.file.update(|stored| {
            let mut document = load(stored)?.document;
            document.accounts.retain(|account| account.id != BOB_ID);
            if drop_sessions {
                assert_eq!(document.remove_account_sessions(&bob), 1);
            }
            encode(document)
        })
    };
    assert_eq!(
        remove_bob(false).err(),
        Some(AccountStoreError::Inconsistent(
            Inconsistency::UnknownSessionAccount
        ))
    );
    assert!(
        unchanged(dir.path(), &content),
        "a refused account removal changed the store"
    );

    remove_bob(true).expect("the account and its sessions are removed together");
    assert_holders(dir.path(), [Some(ALICE_ID), Some(ALICE_ID), None]);
    let expected = edited(
        sessions_of(
            legacy(),
            &[(ALICE_ID, ALICE_LAPTOP), (ALICE_ID, ALICE_PHONE)],
        ),
        |doc| {
            doc["accounts"].as_array_mut().unwrap().remove(1);
        },
    );
    assert!(
        persisted(dir.path()) == expected,
        "removing the account changed more than the account and its sessions"
    );
}

#[test]
fn an_absent_store_reads_as_disabled_without_creating_storage() {
    let dir = TempDir::new().unwrap();
    let disabled = Seen {
        mode: MultiUserMode::Off,
        owner: None,
        accounts: Vec::new(),
        account: None,
    };
    for (case, store) in [
        ("absent file", store_in(dir.path())),
        ("absent directory", store_in(&dir.path().join("missing"))),
    ] {
        for (index, token) in [Some(KNOWN_TOKEN), Some(""), None].into_iter().enumerate() {
            assert_eq!(
                seen(&snapshot(&store, token)),
                disabled,
                "{case}: cookie {index}"
            );
        }
    }
    assert!(names(dir.path()).is_empty(), "a lookup created storage");
}

#[test]
fn a_snapshot_names_the_caller_only_for_a_stored_session_in_an_enabled_store() {
    let stored_digest = digest(ALICE_LAPTOP);
    let uppercase = ALICE_LAPTOP.to_uppercase();
    let wrong = [
        Some(KNOWN_TOKEN),
        Some(stored_digest.as_str()),
        Some(uppercase.as_str()),
        Some(&ALICE_LAPTOP[1..]),
        Some(""),
        Some(ALICE_ID),
        None,
    ];
    for (name, mode) in [("on", MultiUserMode::On), ("off", MultiUserMode::Off)] {
        let content = three_sessions(document(name)).to_string();
        let dir = written(&content);
        let store = store_in(dir.path());
        let enabled = mode == MultiUserMode::On;
        let mut rendered = Vec::new();
        for (index, (token, holder)) in FIXTURE_TOKENS
            .into_iter()
            .zip([ALICE_ID, ALICE_ID, BOB_ID])
            .enumerate()
        {
            let taken = snapshot(&store, Some(token));
            assert_eq!(
                seen(&taken),
                view(mode, &[ALICE, BOB], enabled.then_some(holder)),
                "{name}: fixture session {index}"
            );
            rendered.push(format!("{taken:?}"));
        }
        for (index, token) in wrong.into_iter().enumerate() {
            assert_eq!(
                seen(&snapshot(&store, token)),
                view(mode, &[ALICE, BOB], None),
                "{name}: cookie {index}"
            );
        }

        let mut secrets = vec![
            "password_hash".to_owned(),
            "token_sha256".to_owned(),
            "argon2".to_owned(),
        ];
        secrets.extend(FIXTURE_TOKENS.map(str::to_owned));
        secrets.extend(FIXTURE_TOKENS.map(digest));
        secrets.extend(
            persisted(dir.path())["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|account| account["password_hash"].as_str().unwrap().to_owned()),
        );
        for (index, text) in rendered.iter().enumerate() {
            for secret in &secrets {
                assert!(
                    !text.contains(secret.as_str()),
                    "{name}: snapshot {index} reveals a secret"
                );
            }
        }
        assert!(
            unchanged(dir.path(), &content),
            "{name}: a lookup changed the store"
        );
        assert_eq!(names(dir.path()), [FILE], "{name}");
    }
}

#[test]
fn revoked_sessions_leave_later_snapshots_without_a_caller() {
    let dir = written(&three_sessions(legacy()).to_string());
    let store = store_in(dir.path());
    let earlier = snapshot(&store, Some(ALICE_LAPTOP));
    assert_eq!(store.sign_out(ALICE_LAPTOP), Ok(SignOut::Revoked));
    assert_eq!(store.revoke_account_sessions(&id(BOB_ID)), Ok(1));

    for (index, (token, holder)) in FIXTURE_TOKENS
        .into_iter()
        .zip([None, Some(ALICE_ID), None])
        .enumerate()
    {
        assert_eq!(
            seen(&snapshot(&store, Some(token))),
            view(MultiUserMode::On, &[ALICE, BOB], holder),
            "fixture session {index}"
        );
    }
    assert_eq!(
        seen(&earlier),
        view(MultiUserMode::On, &[ALICE, BOB], Some(ALICE_ID)),
        "a revocation rewrote an earlier snapshot"
    );
}

#[test]
fn unusable_stores_fail_a_snapshot_with_or_without_a_cookie() {
    let cases = [
        (
            "truncated",
            "{\"version\":1".to_owned(),
            AccountStoreError::Malformed,
        ),
        (
            "legacy sessions key",
            edited(three_sessions(legacy()), |doc| doc["sessions"] = json!([])).to_string(),
            AccountStoreError::Malformed,
        ),
        (
            "unsupported version",
            edited(three_sessions(legacy()), |doc| doc["version"] = json!(2)).to_string(),
            AccountStoreError::UnsupportedVersion,
        ),
        (
            "duplicate digest",
            sessions_of(
                legacy(),
                &[(ALICE_ID, ALICE_LAPTOP), (BOB_ID, ALICE_LAPTOP)],
            )
            .to_string(),
            AccountStoreError::Inconsistent(Inconsistency::DuplicateSessionDigest),
        ),
        (
            "disabled store holding a session of a removed account",
            sessions_of(
                document("off"),
                &[(ALICE_ID, ALICE_LAPTOP), (CAROL_ID, BOB_LAPTOP)],
            )
            .to_string(),
            AccountStoreError::Inconsistent(Inconsistency::UnknownSessionAccount),
        ),
    ];
    for (case, content, expected) in cases {
        let dir = written(&content);
        let store = store_in(dir.path());
        for (index, token) in [Some(ALICE_LAPTOP), Some(KNOWN_TOKEN), None]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                store.state_with_session(token).err(),
                Some(expected),
                "{case}: cookie {index}"
            );
        }
        assert_eq!(store.state().err(), Some(expected), "{case}");
        assert_eq!(
            store.session_account(ALICE_LAPTOP).err(),
            Some(expected),
            "{case}"
        );
        assert!(
            unchanged(dir.path(), &content),
            "{case}: the unusable store was changed"
        );
        assert_eq!(names(dir.path()), [FILE], "{case}");
    }

    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(FILE)).unwrap();
    let store = store_in(dir.path());
    for (index, token) in [Some(ALICE_LAPTOP), None].into_iter().enumerate() {
        let error = store.state_with_session(token).err();
        assert!(
            matches!(
                error,
                Some(AccountStoreError::Storage(StorageError(
                    StoreFileError::Unreadable(_)
                )))
            ),
            "cookie {index}: {error:?}"
        );
    }
    assert!(dir.path().join(FILE).is_dir());
    assert_eq!(names(dir.path()), [FILE]);
}

#[test]
fn a_snapshot_takes_its_mode_and_caller_from_the_one_image_it_read() {
    let images = [
        (
            three_sessions(document("on")),
            view(MultiUserMode::On, &[ALICE, BOB], Some(ALICE_ID)),
        ),
        (
            three_sessions(document("off")),
            view(MultiUserMode::Off, &[ALICE, BOB], None),
        ),
        (
            sessions_of(document("on"), &[(BOB_ID, ALICE_LAPTOP)]),
            view(MultiUserMode::On, &[ALICE, BOB], Some(BOB_ID)),
        ),
    ];
    for (read, (image, expected)) in images.iter().enumerate() {
        for (stored, (other, current)) in images.iter().enumerate() {
            if stored == read {
                continue;
            }
            let case = format!("image {read} read while image {stored} is stored");
            let dir = written(&other.to_string());
            let store = store_in(dir.path());
            let mut reads = 0;
            let taken = store
                .state_with_session_from(Some(ALICE_LAPTOP), |file| {
                    reads += 1;
                    rewrite(dir.path(), image);
                    let result = file.read();
                    rewrite(dir.path(), other);
                    result
                })
                .unwrap_or_else(|error| panic!("{case}: {error:?}"));
            assert_eq!(reads, 1, "{case}");
            assert_eq!(seen(&taken), *expected, "{case}");

            assert_eq!(
                seen(&snapshot(&store, Some(ALICE_LAPTOP))),
                *current,
                "{case}: the next snapshot missed the stored image"
            );
            assert_eq!(
                seen(&taken),
                *expected,
                "{case}: the earlier snapshot changed"
            );
            assert_eq!(names(dir.path()), [FILE], "{case}");
        }
    }
}

#[test]
fn each_snapshot_follows_the_store_while_earlier_ones_keep_their_image() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let login = signed_in(&store, "Bob", BOB_PASSWORD);
    let token = Some(login.token().as_str());
    let first = snapshot(&store, token);

    let promoted = edited(persisted(dir.path()), |doc| {
        doc["accounts"][1]["username"] = json!("BOB");
        doc["accounts"][1]["role"] = json!("admin");
    });
    rewrite(dir.path(), &promoted);
    let second = snapshot(&store, token);
    rewrite(
        dir.path(),
        &edited(promoted.clone(), |doc| doc["mode"] = json!("off")),
    );
    let third = snapshot(&store, token);
    rewrite(dir.path(), &promoted);
    let fourth = snapshot(&store, token);

    let promoted_bob = (BOB_ID, "BOB", AccountRole::Admin);
    let expected = [
        view(MultiUserMode::On, &[ALICE, BOB], Some(BOB_ID)),
        view(MultiUserMode::On, &[ALICE, promoted_bob], Some(BOB_ID)),
        view(MultiUserMode::Off, &[ALICE, promoted_bob], None),
        view(MultiUserMode::On, &[ALICE, promoted_bob], Some(BOB_ID)),
    ];
    for (index, (taken, expected)) in [first, second, third, fourth]
        .iter()
        .zip(expected)
        .enumerate()
    {
        assert_eq!(seen(taken), expected, "snapshot {index}");
    }
}

#[test]
fn a_session_bootstrap_publishes_the_owner_and_its_browser_session_together() {
    let empty = json!({"version": 1, "mode": "off", "owner_account_id": null, "accounts": []});
    for (case, initial) in [
        ("absent store", None),
        ("empty disabled store", Some(empty.to_string())),
    ] {
        let dir = TempDir::new().unwrap();
        if let Some(content) = &initial {
            fs::write(dir.path().join(FILE), content).unwrap();
        }
        let login = bootstrapped(&store_in(dir.path()), "Alice.Admin", PASSWORD);
        let token = login.token().as_str();
        let owner = login.account();
        assert_eq!(token.len(), 64, "{case}");
        assert!(
            token
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "{case}: the token is not lowercase hex"
        );
        assert_eq!(owner.username().as_str(), "Alice.Admin", "{case}");
        assert_eq!(owner.role(), AccountRole::Admin, "{case}");
        assert_owner_with_sessions(dir.path(), owner, PASSWORD, &[token]);
        assert_eq!(names(dir.path()), [FILE, LOCK], "{case}");

        let reopened = store_in(dir.path());
        let state = reopened.state().expect("the bootstrapped store loads");
        assert_eq!(state.mode(), MultiUserMode::On, "{case}");
        assert_eq!(state.owner(), Some(owner.id()), "{case}");
        let accounts: Vec<Member> = state.accounts().iter().map(member).collect();
        assert_eq!(accounts, [member(owner)], "{case}");
        let account = resolved(&reopened, token).expect("the bootstrap token resolves");
        assert_eq!(member(&account), member(owner), "{case}");
        assert_eq!(
            seen(&snapshot(&reopened, Some(token))).account,
            Some(member(owner)),
            "{case}"
        );
        let stored_digest = digest(token);
        let other_digit = if token.starts_with('0') { "1" } else { "0" };
        let altered = format!("{other_digit}{}", &token[1..]);
        let uppercase_first = format!("A{}", &token[1..]);
        for (label, unrelated) in [
            ("the known fixture token", KNOWN_TOKEN),
            ("a fixture session token", ALICE_LAPTOP),
            ("the stored digest", stored_digest.as_str()),
            ("the token with its first digit changed", altered.as_str()),
            (
                "the token with an uppercase first digit",
                uppercase_first.as_str(),
            ),
            ("the token without its last digit", &token[..63]),
            ("an empty token", ""),
            ("the owner account id", owner.id().as_str()),
        ] {
            assert!(unrelated != token, "{case}: {label} is the issued token");
            assert!(
                resolved(&reopened, unrelated).is_none(),
                "{case}: {label} resolved"
            );
        }
        let rendered = format!("{login:?}");
        for (label, secret) in [
            ("the token", token),
            ("the password", PASSWORD),
            ("the stored digest", stored_digest.as_str()),
            ("a verifier", "argon2"),
        ] {
            assert!(
                !rendered.contains(secret),
                "{case}: the session debug output reveals {label}"
            );
        }
    }
}

#[test]
fn a_bootstrap_session_coexists_with_later_sign_ins() {
    let dir = TempDir::new().unwrap();
    let first = bootstrapped(&store_in(dir.path()), "Alice", PASSWORD);
    let later = signed_in(&store_in(dir.path()), "alice", PASSWORD);
    let tokens = [first.token().as_str(), later.token().as_str()];
    assert!(
        tokens[0] != tokens[1],
        "the bootstrap and sign-in tokens are equal"
    );
    assert_owner_with_sessions(dir.path(), first.account(), PASSWORD, &tokens);
    let reopened = store_in(dir.path());
    for token in tokens {
        let account = resolved(&reopened, token).expect("both sessions resolve");
        assert_eq!(member(&account), member(first.account()));
    }
}

#[test]
fn a_credential_only_bootstrap_still_publishes_no_session() {
    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    let admin = store
        .bootstrap_first_admin("Alice.Admin", PASSWORD)
        .expect("the first admin is created");
    assert_owner_with_sessions(dir.path(), &admin, PASSWORD, &[]);
    assert!(persisted(dir.path()).get("browser_sessions").is_none());
    let published = publications(&store);
    assert_eq!(published.len(), 1, "publication requests");
    assert!(
        published[0] == persisted(dir.path()),
        "storage holds a different document than the one published"
    );
    let (state, caller) = snapshot(&store_in(dir.path()), Some(KNOWN_TOKEN));
    assert_eq!(state.owner(), Some(admin.id()));
    assert!(caller.is_none());
    assert_eq!(names(dir.path()), [FILE, LOCK]);
}

#[test]
fn invalid_session_bootstrap_inputs_are_refused_before_anything_is_written() {
    let cases = [
        (
            "one-character username",
            "a",
            PASSWORD,
            AccountStoreError::Username(UsernameError::InvalidLength),
        ),
        (
            "username starting with a hyphen",
            "-alice",
            PASSWORD,
            AccountStoreError::Username(UsernameError::InvalidFirstCharacter),
        ),
        (
            "username with a space",
            "alice smith",
            PASSWORD,
            AccountStoreError::Username(UsernameError::InvalidCharacter),
        ),
        (
            "reserved username",
            "Owner",
            PASSWORD,
            AccountStoreError::Username(UsernameError::Reserved),
        ),
        (
            "chat alias username",
            "chat-42",
            PASSWORD,
            AccountStoreError::Username(UsernameError::LooksLikeChatAlias),
        ),
        (
            "empty password",
            "Alice",
            "",
            AccountStoreError::Password(PasswordError::TooShort),
        ),
        (
            "seven-character password",
            "Alice",
            "seven c",
            AccountStoreError::Password(PasswordError::TooShort),
        ),
    ];
    let empty = json!({"version": 1, "mode": "off", "owner_account_id": null, "accounts": []});
    for (store_case, initial) in [
        ("absent store", None),
        ("empty disabled store", Some(empty.to_string())),
        (
            "enabled store with sessions",
            Some(three_sessions(legacy()).to_string()),
        ),
        (
            "disabled store with an owner",
            Some(document("off").to_string()),
        ),
    ] {
        let dir = match &initial {
            Some(content) => written(content),
            None => TempDir::new().unwrap(),
        };
        let store = store_in(dir.path());
        for (case, username, password, expected) in cases {
            let error = bootstrap_refused(&store, username, password);
            assert_eq!(error, SignInError::Store(expected), "{store_case}: {case}");
            match &initial {
                Some(content) => {
                    assert!(
                        unchanged(dir.path(), content),
                        "{store_case}: {case}: the store was changed"
                    );
                    assert_eq!(names(dir.path()), [FILE], "{store_case}: {case}");
                }
                None => assert!(names(dir.path()).is_empty(), "{store_case}: {case}"),
            }
            if !password.is_empty() {
                for rendered in [format!("{error:?}"), error.to_string()] {
                    assert!(
                        !rendered.contains(password),
                        "{store_case}: {case}: the error reveals the password"
                    );
                }
            }
        }
        if initial.is_none() {
            assert_eq!(store.state().unwrap().owner(), None, "{store_case}");
        }
    }
}

#[test]
fn initialized_stores_refuse_a_session_bootstrap_and_keep_their_bytes() {
    let fixtures = [
        ("enabled with owner", legacy()),
        ("disabled with owner", document("off")),
        ("enabled with sessions", three_sessions(legacy())),
        ("disabled with sessions", three_sessions(document("off"))),
    ];
    for (case, fixture) in fixtures {
        let content = fixture.to_string();
        let dir = written(&content);
        assert_eq!(
            bootstrap_refused(&store_in(dir.path()), "Alice", PASSWORD),
            SignInError::Store(AccountStoreError::AlreadyInitialized),
            "{case}"
        );
        assert!(
            unchanged(dir.path(), &content),
            "{case}: the store was replaced"
        );
        assert_eq!(names(dir.path()), [FILE, LOCK], "{case}");
    }

    let dir = TempDir::new().unwrap();
    let first = bootstrapped(&store_in(dir.path()), "Alice", PASSWORD);
    let content = fs::read_to_string(dir.path().join(FILE)).unwrap();
    for (username, password) in [
        ("ALICE", "another passphrase"),
        ("Mallory", "mallory's passphrase"),
    ] {
        assert_eq!(
            bootstrap_refused(&store_in(dir.path()), username, password),
            SignInError::Store(AccountStoreError::AlreadyInitialized),
            "{username:?}"
        );
        assert!(
            unchanged(dir.path(), &content),
            "{username:?}: the store was replaced"
        );
    }
    assert_owner_with_sessions(
        dir.path(),
        first.account(),
        PASSWORD,
        &[first.token().as_str()],
    );

    let dir = TempDir::new().unwrap();
    store_in(dir.path())
        .bootstrap_first_admin("Alice", PASSWORD)
        .expect("the first admin is created");
    let content = fs::read_to_string(dir.path().join(FILE)).unwrap();
    assert_eq!(
        bootstrap_refused(&store_in(dir.path()), "Mallory", "mallory's passphrase"),
        SignInError::Store(AccountStoreError::AlreadyInitialized)
    );
    assert!(
        unchanged(dir.path(), &content),
        "the credential-only store was replaced"
    );
}

#[test]
fn unusable_stores_refuse_a_session_bootstrap_without_being_replaced() {
    let empty = json!({"version": 1, "mode": "off", "owner_account_id": null, "accounts": []});
    let cases = [
        (
            "truncated",
            "{\"version\":1".to_owned(),
            AccountStoreError::Malformed,
        ),
        (
            "legacy sessions key",
            spliced("\"sessions\":[]"),
            AccountStoreError::Malformed,
        ),
        (
            "repeated key",
            spliced("\"mode\":\"on\""),
            AccountStoreError::Malformed,
        ),
        (
            "future version",
            edited(legacy(), |doc| doc["version"] = json!(2)).to_string(),
            AccountStoreError::UnsupportedVersion,
        ),
        (
            "enabled without an owner",
            edited(empty.clone(), |doc| doc["mode"] = json!("on")).to_string(),
            AccountStoreError::Inconsistent(Inconsistency::MissingOwner),
        ),
        (
            "duplicate session digest",
            sessions_of(
                legacy(),
                &[(ALICE_ID, ALICE_LAPTOP), (BOB_ID, ALICE_LAPTOP)],
            )
            .to_string(),
            AccountStoreError::Inconsistent(Inconsistency::DuplicateSessionDigest),
        ),
        (
            "ownerless store holding a session",
            sessions_of(empty, &[(ALICE_ID, ALICE_LAPTOP)]).to_string(),
            AccountStoreError::Inconsistent(Inconsistency::UnknownSessionAccount),
        ),
    ];
    for (case, content, expected) in cases {
        let dir = written(&content);
        let store = store_in(dir.path());
        assert_eq!(store.state().err(), Some(expected), "{case}");
        assert_eq!(
            bootstrap_refused(&store, "Alice", PASSWORD),
            SignInError::Store(expected),
            "{case}"
        );
        assert!(
            unchanged(dir.path(), &content),
            "{case}: the store was replaced"
        );
        assert_eq!(names(dir.path()), [FILE, LOCK], "{case}");
    }

    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(FILE)).unwrap();
    let store = store_in(dir.path());
    let unreadable = store.state().err();
    assert!(
        matches!(
            unreadable,
            Some(AccountStoreError::Storage(StorageError(
                StoreFileError::Unreadable(_)
            )))
        ),
        "{unreadable:?}"
    );
    assert_eq!(
        Some(bootstrap_refused(&store, "Alice", PASSWORD)),
        unreadable.map(SignInError::Store)
    );
    assert!(dir.path().join(FILE).is_dir());

    let missing = dir.path().join("missing");
    assert_eq!(
        bootstrap_refused(
            &AccountStore::new(missing.join(FILE)).unwrap(),
            "Alice",
            PASSWORD
        ),
        SignInError::Store(AccountStoreError::Storage(StorageError(
            StoreFileError::Locking(io::ErrorKind::NotFound)
        )))
    );
    assert!(!missing.exists());
}

#[test]
fn concurrent_session_bootstraps_have_one_winner_and_one_session() {
    race_first_admin(&[true, true, true, true]);
}

#[test]
fn concurrent_bootstraps_with_and_without_sessions_have_one_winner() {
    race_first_admin(&[true, false, true, false]);
}

#[test]
fn a_session_bootstrap_hands_storage_one_document_with_the_owner_and_its_session() {
    let empty = json!({"version": 1, "mode": "off", "owner_account_id": null, "accounts": []});
    for (case, initial) in [
        ("absent store", None),
        ("empty disabled store", Some(empty.to_string())),
    ] {
        let dir = TempDir::new().unwrap();
        if let Some(content) = &initial {
            fs::write(dir.path().join(FILE), content).unwrap();
        }
        let store = store_in(dir.path());
        let login = bootstrapped(&store, "Alice", PASSWORD);
        let id = login.account().id().as_str();
        let published = publications(&store);
        assert_eq!(published.len(), 1, "{case}: publication requests");
        let document = &published[0];
        assert!(
            document["mode"] == "on",
            "{case}: the published store is not enabled"
        );
        assert!(
            document["owner_account_id"] == id,
            "{case}: the published owner is not the new admin"
        );
        let accounts = document["accounts"]
            .as_array()
            .expect("the published accounts are a list");
        assert!(
            accounts.len() == 1 && accounts[0]["id"] == id && accounts[0]["role"] == "admin",
            "{case}: the published accounts are not exactly the new admin"
        );
        assert!(
            document["browser_sessions"] == json!([record(id, &digest(login.token().as_str()))]),
            "{case}: the published sessions are not exactly the new session"
        );
        assert!(
            *document == persisted(dir.path()),
            "{case}: storage holds a different document than the one published"
        );
        assert_owner_with_sessions(
            dir.path(),
            login.account(),
            PASSWORD,
            &[login.token().as_str()],
        );
    }
}
