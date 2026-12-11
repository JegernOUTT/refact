use std::fs;
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use argon2::{Algorithm, Argon2, Params, PasswordHasher, Version};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::store_file::StoreFileError;
use crate::{
    verify_password, AccountId, AccountStore, AccountStoreError, Inconsistency, PasswordError,
    ResetCode, ResetLink, ResetLinkError, SignInError, StorageError,
};

const FILE: &str = "multiuser.json";
const LOCK: &str = "multiuser.json.lock";
const PASSWORD: &str = "correct horse battery staple";
const BOB_PASSWORD: &str = "bob's own passphrase";
const NEW_PASSWORD: &str = "bob's brand new passphrase";
const BOB_TOKEN: &str = "5e55105e55105e55105e55105e55105e55105e55105e55105e55105e55105e55";
const ALICE_ID: &str = "0123456789abcdef0123456789abcdef";
const BOB_ID: &str = "fedcba9876543210fedcba9876543210";
const CAROL_ID: &str = "00000000000000000000000000000000";
const KNOWN_CODE: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const KNOWN_DIGEST: &str = "2a8abfa8cb9906290437854193ca6bca41d4d4e26d1d454bd66a35158095e737";
const OTHER_CODE: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";
const ISSUED: u64 = 1_765_000_000;
const DAY: u64 = 24 * 60 * 60;
const LATEST: u64 = 253_402_300_799;
const TICK: Duration = Duration::from_nanos(100);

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

fn document(mode: &str) -> Value {
    let alice = account(
        ALICE_ID,
        "Alice",
        "admin",
        &verifier(PASSWORD, b"alice salt bytes"),
    );
    let bob = account(
        BOB_ID,
        "Bob",
        "user",
        &verifier(BOB_PASSWORD, b"bob's salt bytes"),
    );
    json!({"version": 1, "mode": mode, "owner_account_id": ALICE_ID, "accounts": [alice, bob]})
}

fn legacy() -> Value {
    document("on")
}

fn reset(account_id: &str, digest: &str, expires_at: u64) -> Value {
    json!({"account_id": account_id, "code_sha256": digest, "expires_at": expires_at})
}

fn edited(mut document: Value, edit: impl FnOnce(&mut Value)) -> Value {
    edit(&mut document);
    document
}

fn fractional_reset(account_id: &str, digest: &str, expires_at: u64, nanos: Value) -> Value {
    edited(reset(account_id, digest, expires_at), |record| {
        record["expires_at_nanos"] = nanos
    })
}

fn with_resets(document: Value, resets: Value) -> Value {
    edited(document, |doc| doc["password_resets"] = resets)
}

fn spliced(fields: &str) -> String {
    let legacy = legacy().to_string();
    format!("{},{fields}}}", &legacy[..legacy.len() - 1])
}

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn instant(seconds: u64, nanos: u32) -> SystemTime {
    let since_epoch = Duration::new(seconds, nanos);
    let instant = UNIX_EPOCH + since_epoch;
    assert_eq!(
        instant.duration_since(UNIX_EPOCH).ok(),
        Some(since_epoch),
        "{since_epoch:?} after the epoch is not a realizable clock reading"
    );
    instant
}

fn store_in(dir: &Path) -> AccountStore {
    AccountStore::new(dir.join(FILE)).expect("fixture store path is absolute")
}

fn written(content: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join(FILE), content).unwrap();
    dir
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn bytes(dir: &Path) -> Vec<u8> {
    fs::read(dir.join(FILE)).unwrap()
}

fn persisted(dir: &Path) -> Value {
    serde_json::from_slice(&bytes(dir)).unwrap()
}

fn digest(code: &str) -> String {
    hex::encode(Sha256::digest(code.as_bytes()))
}

fn id(value: &str) -> AccountId {
    AccountId::parse(value).expect("fixture account ids are valid")
}

fn published(store: &AccountStore) -> usize {
    store
        .publications
        .lock()
        .expect("the publication record is intact")
        .len()
}

fn issued(store: &AccountStore, account: &str, now: SystemTime) -> ResetCode {
    let before = published(store);
    let code = store
        .issue_reset_link(&id(account), now)
        .unwrap_or_else(|error| panic!("issuing a reset link for {account} failed: {error:?}"));
    assert_eq!(
        published(store),
        before + 1,
        "an issuance requests one publication"
    );
    code
}

fn issue_refused(store: &AccountStore, account: &str, now: SystemTime) -> ResetLinkError {
    let before = published(store);
    let error = match store.issue_reset_link(&id(account), now) {
        Ok(_) => panic!("a reset link was unexpectedly issued for {account}"),
        Err(error) => error,
    };
    assert_eq!(
        published(store),
        before,
        "a refused issuance requested a publication"
    );
    error
}

fn holder(store: &AccountStore, code: &str, now: SystemTime) -> Option<String> {
    match store.inspect_reset_link(code, now) {
        Ok(ResetLink::Usable(username)) => Some(username.as_str().to_owned()),
        Ok(ResetLink::Unavailable) => None,
        Err(error) => panic!("inspecting a reset link failed: {error:?}"),
    }
}

fn session_token(store: &AccountStore, username: &str, password: &str) -> String {
    store
        .sign_in(username, password)
        .unwrap_or_else(|error| panic!("signing in as {username:?} failed: {error:?}"))
        .token()
        .as_str()
        .to_owned()
}

fn session_holder(store: &AccountStore, token: &str) -> Option<String> {
    store
        .session_account(token)
        .unwrap_or_else(|error| panic!("resolving a session failed: {error:?}"))
        .map(|account| account.username().as_str().to_owned())
}

fn redeemed(store: &AccountStore, code: &str, password: &str, now: SystemTime) -> AccountId {
    let before = published(store);
    let account = store
        .reset_password(code, password, now)
        .unwrap_or_else(|error| panic!("redeeming a reset link failed: {error:?}"));
    assert_eq!(
        published(store),
        before + 1,
        "a redemption requests one publication"
    );
    account
}

fn redeem_refused(
    store: &AccountStore,
    code: &str,
    password: &str,
    now: SystemTime,
) -> ResetLinkError {
    let before = published(store);
    let error = match store.reset_password(code, password, now) {
        Ok(account) => panic!("a reset link was unexpectedly redeemed for {account:?}"),
        Err(error) => error,
    };
    assert_eq!(
        published(store),
        before,
        "a refused redemption requested a publication"
    );
    error
}

fn signs_in(store: &AccountStore, username: &str, password: &str) -> bool {
    match store.sign_in(username, password) {
        Ok(_) => true,
        Err(SignInError::Denied) => false,
        Err(error) => panic!("signing in as {username:?} failed: {error:?}"),
    }
}

fn session(account_id: &str, token: &str) -> Value {
    json!({"account_id": account_id, "token_sha256": digest(token)})
}

fn bob_verifier(document: &Value) -> &str {
    document["accounts"][1]["password_hash"]
        .as_str()
        .expect("the fixture keeps Bob second")
}

fn assert_unusable(case: &str, content: &str, expected: AccountStoreError) {
    let dir = written(content);
    let store = store_in(dir.path());
    assert_eq!(store.state().err(), Some(expected), "{case}");
    for code in [KNOWN_CODE, OTHER_CODE, ""] {
        assert_eq!(
            store.inspect_reset_link(code, at(ISSUED)).err(),
            Some(expected),
            "{case}"
        );
    }
    for account in [ALICE_ID, BOB_ID, CAROL_ID] {
        assert_eq!(
            issue_refused(&store, account, at(ISSUED)),
            ResetLinkError::Store(expected),
            "{case}: {account}"
        );
    }
    for code in [KNOWN_CODE, OTHER_CODE, ""] {
        for password in [NEW_PASSWORD, ""] {
            assert_eq!(
                redeem_refused(&store, code, password, at(ISSUED)),
                ResetLinkError::Store(expected),
                "{case}: redeeming {code:?}"
            );
        }
    }
    assert_eq!(names(dir.path()), [FILE], "{case}");
    assert!(
        bytes(dir.path()) == content.as_bytes(),
        "{case}: the refused document was changed"
    );
}

#[test]
fn an_issued_link_names_its_account_after_reopening_until_it_expires() {
    let dir = written(&legacy().to_string());
    let code = issued(&store_in(dir.path()), BOB_ID, at(ISSUED));
    assert!(
        code.as_str().len() == 64
            && code
                .as_str()
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "the code is not 32 bytes of lowercase hex"
    );
    let expected = with_resets(
        legacy(),
        json!([reset(BOB_ID, &digest(code.as_str()), ISSUED + DAY)]),
    );
    assert!(
        persisted(dir.path()) == expected,
        "the store does not hold exactly the digest, account and expiry"
    );

    let reopened = store_in(dir.path());
    let checks = [
        (ISSUED, Some("Bob")),
        (ISSUED + DAY / 2, Some("Bob")),
        (ISSUED + DAY - 1, Some("Bob")),
        (ISSUED + DAY, None),
        (ISSUED + DAY + 1, None),
        (ISSUED + 30 * DAY, None),
    ];
    for (now, expected) in checks {
        assert_eq!(
            holder(&reopened, code.as_str(), at(now)).as_deref(),
            expected,
            "inspected {} seconds after issuance",
            now - ISSUED
        );
    }
    let just_before = at(ISSUED + DAY) - TICK;
    assert_eq!(
        holder(&reopened, code.as_str(), just_before).as_deref(),
        Some("Bob")
    );
}

#[test]
fn a_fractional_issuance_time_keeps_exactly_24_hours_after_reopening() {
    for fraction in [100, 750_000_100, 999_999_900] {
        let dir = written(&legacy().to_string());
        let now = instant(ISSUED, fraction);
        let code = issued(&store_in(dir.path()), ALICE_ID, now);
        let expected = with_resets(
            legacy(),
            json!([fractional_reset(
                ALICE_ID,
                &digest(code.as_str()),
                ISSUED + DAY,
                json!(fraction)
            )]),
        );
        assert!(
            persisted(dir.path()) == expected,
            "fraction {fraction}: the store does not hold the exact deadline"
        );

        let reopened = store_in(dir.path());
        let deadline = now + Duration::from_secs(DAY);
        let checks = [
            (at(ISSUED + DAY), Some("Alice")),
            (deadline - TICK, Some("Alice")),
            (deadline, None),
            (deadline + TICK, None),
            (at(ISSUED + DAY + 1), None),
        ];
        for (index, (when, expected)) in checks.into_iter().enumerate() {
            assert_eq!(
                holder(&reopened, code.as_str(), when).as_deref(),
                expected,
                "fraction {fraction}: check {index}"
            );
        }
    }
}

#[test]
fn stored_fractions_finer_than_the_clock_keep_their_exact_boundary() {
    let deadline = ISSUED + DAY;
    let cases = [
        (1, instant(deadline, 0), instant(deadline, 100)),
        (
            750_000_123,
            instant(deadline, 750_000_100),
            instant(deadline, 750_000_200),
        ),
        (
            999_999_999,
            instant(deadline, 999_999_900),
            instant(deadline + 1, 0),
        ),
    ];
    for (fraction, last_open, first_closed) in cases {
        let record = fractional_reset(ALICE_ID, KNOWN_DIGEST, deadline, json!(fraction));
        let stored = with_resets(legacy(), json!([record.clone()])).to_string();
        let dir = written(&stored);
        let store = store_in(dir.path());
        let checks = [
            (at(deadline), Some("Alice")),
            (last_open, Some("Alice")),
            (first_closed, None),
        ];
        for (index, (when, expected)) in checks.into_iter().enumerate() {
            assert_eq!(
                holder(&store, KNOWN_CODE, when).as_deref(),
                expected,
                "fraction {fraction}: check {index}"
            );
        }
        assert!(
            bytes(dir.path()) == stored.as_bytes(),
            "fraction {fraction}: inspection changed the stored bytes"
        );

        session_token(&store, "Bob", BOB_PASSWORD);
        assert!(
            persisted(dir.path())["password_resets"] == json!([record]),
            "fraction {fraction}: an unrelated write changed the stored deadline"
        );
        let reopened = store_in(dir.path());
        for (index, (when, expected)) in checks.into_iter().enumerate() {
            assert_eq!(
                holder(&reopened, KNOWN_CODE, when).as_deref(),
                expected,
                "fraction {fraction}: check {index} after reopening"
            );
        }
    }
}

#[test]
fn whole_second_deadlines_have_no_fraction_and_keep_their_stored_form() {
    let records = [
        ("legacy", reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY)),
        (
            "explicit zero",
            fractional_reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY, json!(0)),
        ),
    ];
    for (case, record) in records {
        let stored = with_resets(legacy(), json!([record]));
        let dir = written(&stored.to_string());
        let store = store_in(dir.path());
        let deadline = at(ISSUED + DAY);
        assert_eq!(
            holder(&store, KNOWN_CODE, deadline - TICK).as_deref(),
            Some("Bob"),
            "{case}"
        );
        assert_eq!(holder(&store, KNOWN_CODE, deadline), None, "{case}");
        assert!(
            bytes(dir.path()) == stored.to_string().as_bytes(),
            "{case}: inspection changed the stored bytes"
        );

        session_token(&store, "Alice", PASSWORD);
        assert!(
            persisted(dir.path())["password_resets"]
                == json!([reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY)]),
            "{case}: an unrelated write did not keep the whole-second record"
        );
        let reopened = store_in(dir.path());
        assert_eq!(
            holder(&reopened, KNOWN_CODE, deadline - TICK).as_deref(),
            Some("Bob"),
            "{case}"
        );
        assert_eq!(holder(&reopened, KNOWN_CODE, deadline), None, "{case}");
    }
}

#[test]
fn inspection_neither_publishes_consumes_nor_signs_anyone_in() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let code = issued(&store, BOB_ID, at(ISSUED));
    let before = bytes(dir.path());
    let entries = names(dir.path());
    let publications = published(&store);
    for attempt in 0..5 {
        assert_eq!(
            holder(&store, code.as_str(), at(ISSUED + attempt)).as_deref(),
            Some("Bob"),
            "inspection {attempt}"
        );
        assert_eq!(
            holder(&store, OTHER_CODE, at(ISSUED + attempt)),
            None,
            "inspection {attempt}"
        );
    }
    assert_eq!(published(&store), publications);
    assert!(
        bytes(dir.path()) == before,
        "inspection changed the stored bytes"
    );
    assert_eq!(names(dir.path()), entries);
    assert!(persisted(dir.path()).get("browser_sessions").is_none());
    assert_eq!(session_holder(&store, code.as_str()), None);
    let state = store.state().expect("the store stays readable");
    assert_eq!(state.accounts().len(), 2);
}

#[test]
fn reset_codes_and_session_tokens_are_not_interchangeable() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let code = issued(&store, ALICE_ID, at(ISSUED));
    let token = session_token(&store, "Alice", PASSWORD);
    assert_eq!(session_holder(&store, code.as_str()), None);
    assert_eq!(holder(&store, &token, at(ISSUED)), None);
    assert_eq!(session_holder(&store, &token).as_deref(), Some("Alice"));
    assert_eq!(
        holder(&store, code.as_str(), at(ISSUED)).as_deref(),
        Some("Alice")
    );
    let stored = persisted(dir.path());
    assert!(
        stored["browser_sessions"]
            == json!([{"account_id": ALICE_ID, "token_sha256": digest(&token)}]),
        "the session record is not the one sign-in issued"
    );
    assert!(
        stored["password_resets"] == json!([reset(ALICE_ID, &digest(code.as_str()), ISSUED + DAY)]),
        "the reset record is not the one issuance stored"
    );
}

#[test]
fn a_second_issuance_replaces_only_that_accounts_outstanding_link() {
    let expired_alice = reset(ALICE_ID, KNOWN_DIGEST, 7);
    let dir = written(&with_resets(legacy(), json!([expired_alice])).to_string());
    let store = store_in(dir.path());
    let token = session_token(&store, "Bob", BOB_PASSWORD);
    let first = issued(&store, BOB_ID, at(ISSUED));
    let second = issued(&store, BOB_ID, at(ISSUED + 60));
    assert!(
        first.as_str() != second.as_str(),
        "the second issuance reused the first code"
    );
    let reopened = store_in(dir.path());
    assert_eq!(holder(&reopened, first.as_str(), at(ISSUED + 61)), None);
    assert_eq!(
        holder(&reopened, second.as_str(), at(ISSUED + 61)).as_deref(),
        Some("Bob")
    );
    assert_eq!(holder(&reopened, KNOWN_CODE, at(ISSUED + 61)), None);
    assert_eq!(
        holder(&reopened, KNOWN_CODE, at(6)).as_deref(),
        Some("Alice")
    );
    assert_eq!(session_holder(&reopened, &token).as_deref(), Some("Bob"));
    let expected = edited(legacy(), |doc| {
        doc["browser_sessions"] = json!([{"account_id": BOB_ID, "token_sha256": digest(&token)}]);
        doc["password_resets"] = json!([
            reset(ALICE_ID, KNOWN_DIGEST, 7),
            reset(BOB_ID, &digest(second.as_str()), ISSUED + 60 + DAY),
        ]);
    });
    assert!(
        persisted(dir.path()) == expected,
        "the second issuance touched more than Bob's outstanding link"
    );

    let alice = issued(&reopened, ALICE_ID, at(ISSUED + 120));
    assert_eq!(holder(&reopened, KNOWN_CODE, at(6)), None);
    assert_eq!(
        holder(&reopened, alice.as_str(), at(ISSUED + 120)).as_deref(),
        Some("Alice")
    );
    assert_eq!(
        holder(&reopened, second.as_str(), at(ISSUED + 120)).as_deref(),
        Some("Bob")
    );
    assert_eq!(
        persisted(dir.path())["password_resets"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

#[test]
fn bad_unknown_and_foreign_codes_are_unavailable() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let code = issued(&store, BOB_ID, at(ISSUED)).as_str().to_owned();
    let mut flipped = code.clone().into_bytes();
    flipped[63] = if flipped[63] == b'0' { b'1' } else { b'0' };
    let flipped = String::from_utf8(flipped).unwrap();
    let candidates = [
        ("last digit changed", flipped),
        ("uppercase", format!("A{}", &code[1..]).to_uppercase()),
        ("truncated", code[..63].to_owned()),
        ("extended", format!("{code}0")),
        ("padded", format!(" {code}")),
        ("stored digest", digest(&code)),
        ("never issued", OTHER_CODE.to_owned()),
        ("non-hex", "g".repeat(64)),
        ("empty", String::new()),
    ];
    for (case, candidate) in &candidates {
        assert!(candidate != &code, "{case}: the candidate equals the code");
        assert_eq!(holder(&store, candidate, at(ISSUED)), None, "{case}");
    }
    assert_eq!(holder(&store, &code, at(ISSUED)).as_deref(), Some("Bob"));
}

#[test]
fn inspection_derives_the_sha256_of_the_exact_code_text() {
    let malformed = [
        KNOWN_CODE.to_uppercase(),
        KNOWN_CODE[..62].to_owned(),
        format!("{KNOWN_CODE}00"),
        "z".repeat(64),
        String::new(),
    ];
    assert!(
        digest(KNOWN_CODE) == KNOWN_DIGEST,
        "the fixture digest is not the SHA-256 of the fixture code"
    );
    for (index, code) in malformed.iter().enumerate() {
        let stored = with_resets(
            legacy(),
            json!([
                reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY),
                reset(ALICE_ID, &digest(code), ISSUED + DAY)
            ]),
        );
        let dir = written(&stored.to_string());
        let store = store_in(dir.path());
        assert_eq!(
            holder(&store, KNOWN_CODE, at(ISSUED)).as_deref(),
            Some("Bob"),
            "fixture {index}"
        );
        assert_eq!(
            holder(&store, KNOWN_DIGEST, at(ISSUED)),
            None,
            "fixture {index}"
        );
        assert_eq!(
            holder(&store, code, at(ISSUED)),
            None,
            "a stored digest of malformed code {index} was accepted"
        );
        assert!(
            bytes(dir.path()) == stored.to_string().as_bytes(),
            "fixture {index}: inspection changed the stored bytes"
        );
    }
}

#[test]
fn issuance_is_refused_without_change_for_unknown_accounts_and_disabled_stores() {
    let enabled = legacy().to_string();
    let disabled = document("off").to_string();
    let cases = [
        (
            "unknown account",
            &enabled,
            CAROL_ID,
            ResetLinkError::UnknownAccount,
        ),
        (
            "disabled store",
            &disabled,
            ALICE_ID,
            ResetLinkError::Disabled,
        ),
        (
            "disabled store user",
            &disabled,
            BOB_ID,
            ResetLinkError::Disabled,
        ),
    ];
    for (case, content, account, expected) in cases {
        let dir = written(content);
        let store = store_in(dir.path());
        assert_eq!(
            issue_refused(&store, account, at(ISSUED)),
            expected,
            "{case}"
        );
        assert_eq!(names(dir.path()), [FILE], "{case}");
        assert!(
            bytes(dir.path()) == content.as_bytes(),
            "{case}: the refused document was changed"
        );
    }

    let dir = TempDir::new().unwrap();
    for store in [store_in(dir.path()), store_in(&dir.path().join("missing"))] {
        assert_eq!(
            issue_refused(&store, ALICE_ID, at(ISSUED)),
            ResetLinkError::Disabled
        );
        assert_eq!(holder(&store, KNOWN_CODE, at(ISSUED)), None);
    }
    assert!(names(dir.path()).is_empty(), "a refusal created storage");
}

#[test]
fn links_in_a_disabled_store_are_unavailable_without_change() {
    let stored = with_resets(
        document("off"),
        json!([reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY)]),
    )
    .to_string();
    let dir = written(&stored);
    let store = store_in(dir.path());
    assert_eq!(holder(&store, KNOWN_CODE, at(ISSUED)), None);
    assert_eq!(published(&store), 0);
    assert_eq!(names(dir.path()), [FILE]);
    assert!(
        bytes(dir.path()) == stored.as_bytes(),
        "inspection changed a disabled store"
    );
    rewrite_mode(dir.path(), "on");
    assert_eq!(
        holder(&store, KNOWN_CODE, at(ISSUED)).as_deref(),
        Some("Bob")
    );
}

fn rewrite_mode(dir: &Path, mode: &str) {
    let document = edited(persisted(dir), |doc| doc["mode"] = json!(mode));
    fs::write(dir.join(FILE), document.to_string()).unwrap();
}

#[test]
fn a_stale_precheck_is_rechecked_under_the_lock() {
    let stale: [(&str, fn(&mut Value), ResetLinkError); 4] = [
        (
            "mode turned off",
            |doc| doc["mode"] = json!("off"),
            ResetLinkError::Disabled,
        ),
        (
            "account removed",
            |doc| {
                doc["accounts"].as_array_mut().unwrap().remove(1);
            },
            ResetLinkError::UnknownAccount,
        ),
        (
            "store corrupted",
            |doc| *doc = json!("not an account store"),
            ResetLinkError::Store(AccountStoreError::Malformed),
        ),
        (
            "store made inconsistent",
            |doc| doc["owner_account_id"] = json!(CAROL_ID),
            ResetLinkError::Store(AccountStoreError::Inconsistent(Inconsistency::UnknownOwner)),
        ),
    ];
    for (case, edit, expected) in stale {
        let dir = written(&legacy().to_string());
        let store = store_in(dir.path());
        let content = edited(legacy(), edit).to_string();
        fs::write(dir.path().join(FILE), &content).unwrap();
        assert_eq!(
            store
                .publish_reset(
                    &id(BOB_ID),
                    KNOWN_DIGEST.to_owned(),
                    Duration::from_secs(ISSUED + DAY),
                )
                .err(),
            Some(expected),
            "{case}"
        );
        assert_eq!(published(&store), 0, "{case}");
        assert!(
            bytes(dir.path()) == content.as_bytes(),
            "{case}: the stale issuance changed the store"
        );
    }

    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let token = session_token(&store, "Alice", PASSWORD);
    store
        .publish_reset(
            &id(BOB_ID),
            KNOWN_DIGEST.to_owned(),
            Duration::from_secs(ISSUED + DAY),
        )
        .unwrap_or_else(|error| panic!("an unrelated change refused the issuance: {error:?}"));
    assert_eq!(session_holder(&store, &token).as_deref(), Some("Alice"));
    assert_eq!(
        holder(&store, KNOWN_CODE, at(ISSUED)).as_deref(),
        Some("Bob")
    );
}

#[test]
fn unusable_stores_are_errors_rather_than_unavailable_links() {
    let cases = [
        (
            "truncated",
            "{\"version\":1".to_owned(),
            AccountStoreError::Malformed,
        ),
        (
            "not an object",
            "[]".to_owned(),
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
        (
            "dangling reset",
            with_resets(
                legacy(),
                json!([reset(CAROL_ID, KNOWN_DIGEST, ISSUED + DAY)]),
            )
            .to_string(),
            AccountStoreError::Inconsistent(Inconsistency::UnknownResetAccount),
        ),
    ];
    for (case, content, expected) in cases {
        assert_unusable(case, &content, expected);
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
    let inspected = store.inspect_reset_link(KNOWN_CODE, at(ISSUED)).err();
    assert!(inspected.is_some_and(unreadable), "{inspected:?}");
    match issue_refused(&store, ALICE_ID, at(ISSUED)) {
        ResetLinkError::Store(error) => assert!(unreadable(error), "{error:?}"),
        other => panic!("expected a storage error, got {other:?}"),
    }
    match redeem_refused(&store, KNOWN_CODE, NEW_PASSWORD, at(ISSUED)) {
        ResetLinkError::Store(error) => assert!(unreadable(error), "{error:?}"),
        other => panic!("expected a storage error, got {other:?}"),
    }
    assert_eq!(names(dir.path()), [FILE]);
}

#[test]
fn reset_records_are_validated_with_the_document_and_refusals_keep_bytes() {
    let resets = |records: Value| with_resets(legacy(), records).to_string();
    let beyond = LATEST + 1;
    let inconsistent = [
        (
            json!([reset(&ALICE_ID.to_uppercase(), KNOWN_DIGEST, ISSUED)]),
            Inconsistency::InvalidAccountId,
        ),
        (
            json!([reset(&ALICE_ID[1..], KNOWN_DIGEST, ISSUED)]),
            Inconsistency::InvalidAccountId,
        ),
        (
            json!([reset("", KNOWN_DIGEST, ISSUED)]),
            Inconsistency::InvalidAccountId,
        ),
        (
            json!([reset(CAROL_ID, KNOWN_DIGEST, ISSUED)]),
            Inconsistency::UnknownResetAccount,
        ),
        (
            json!([reset(ALICE_ID, "", ISSUED)]),
            Inconsistency::InvalidResetDigest,
        ),
        (
            json!([reset(ALICE_ID, &KNOWN_DIGEST[1..], ISSUED)]),
            Inconsistency::InvalidResetDigest,
        ),
        (
            json!([reset(ALICE_ID, &format!("{KNOWN_DIGEST}0"), ISSUED)]),
            Inconsistency::InvalidResetDigest,
        ),
        (
            json!([reset(ALICE_ID, &KNOWN_DIGEST.to_uppercase(), ISSUED)]),
            Inconsistency::InvalidResetDigest,
        ),
        (
            json!([reset(ALICE_ID, &KNOWN_DIGEST.replace('a', "g"), ISSUED)]),
            Inconsistency::InvalidResetDigest,
        ),
        (
            json!([reset(ALICE_ID, KNOWN_DIGEST, beyond)]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([reset(ALICE_ID, KNOWN_DIGEST, i64::MAX as u64)]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([reset(ALICE_ID, KNOWN_DIGEST, u64::MAX)]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([fractional_reset(
                ALICE_ID,
                KNOWN_DIGEST,
                ISSUED,
                json!(1_000_000_000)
            )]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([fractional_reset(
                ALICE_ID,
                KNOWN_DIGEST,
                ISSUED,
                json!(u32::MAX)
            )]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([fractional_reset(ALICE_ID, KNOWN_DIGEST, beyond, json!(0))]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([fractional_reset(
                ALICE_ID,
                KNOWN_DIGEST,
                u64::MAX,
                json!(999_999_999)
            )]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([fractional_reset(
                ALICE_ID,
                KNOWN_DIGEST,
                u64::MAX,
                json!(1_000_000_000)
            )]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([fractional_reset(
                ALICE_ID,
                KNOWN_DIGEST,
                u64::MAX,
                json!(u32::MAX)
            )]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            json!([
                reset(ALICE_ID, KNOWN_DIGEST, ISSUED),
                reset(ALICE_ID, KNOWN_DIGEST, ISSUED + 1)
            ]),
            Inconsistency::DuplicateResetDigest,
        ),
        (
            json!([
                reset(ALICE_ID, KNOWN_DIGEST, ISSUED),
                reset(BOB_ID, KNOWN_DIGEST, ISSUED)
            ]),
            Inconsistency::DuplicateResetDigest,
        ),
    ];
    for (index, (records, problem)) in inconsistent.into_iter().enumerate() {
        assert_unusable(
            &format!("inconsistent reset {index}"),
            &resets(records),
            AccountStoreError::Inconsistent(problem),
        );
    }

    let malformed = [
        resets(json!({})),
        resets(Value::Null),
        resets(json!([KNOWN_DIGEST])),
        resets(json!([{"code_sha256": KNOWN_DIGEST, "expires_at": ISSUED}])),
        resets(json!([{"account_id": ALICE_ID, "expires_at": ISSUED}])),
        resets(json!([{"account_id": ALICE_ID, "code_sha256": KNOWN_DIGEST}])),
        resets(json!([{"account_id": ALICE_ID, "code_sha256": KNOWN_DIGEST, "expires_at": -1}])),
        resets(json!([{"account_id": ALICE_ID, "code_sha256": KNOWN_DIGEST, "expires_at": 1.5}])),
        resets(json!([{"account_id": ALICE_ID, "code_sha256": KNOWN_DIGEST, "expires_at": "1"}])),
        resets(json!([{"account_id": ALICE_ID, "code_sha256": 7, "expires_at": ISSUED}])),
        resets(json!([fractional_reset(
            ALICE_ID,
            KNOWN_DIGEST,
            ISSUED,
            json!(-1)
        )])),
        resets(json!([fractional_reset(
            ALICE_ID,
            KNOWN_DIGEST,
            ISSUED,
            json!(0.5)
        )])),
        resets(json!([fractional_reset(
            ALICE_ID,
            KNOWN_DIGEST,
            ISSUED,
            json!(1e3)
        )])),
        resets(json!([fractional_reset(
            ALICE_ID,
            KNOWN_DIGEST,
            ISSUED,
            json!("1")
        )])),
        resets(json!([fractional_reset(
            ALICE_ID,
            KNOWN_DIGEST,
            ISSUED,
            Value::Null
        )])),
        resets(json!([fractional_reset(
            ALICE_ID,
            KNOWN_DIGEST,
            ISSUED,
            json!(u64::from(u32::MAX) + 1)
        )])),
        resets(json!([{
            "account_id": ALICE_ID,
            "code_sha256": KNOWN_DIGEST,
            "expires_at": ISSUED,
            "code": KNOWN_CODE
        }])),
        spliced(&format!(
            r#""password_resets":[{{"account_id":"{BOB_ID}","account_id":"{ALICE_ID}","code_sha256":"{KNOWN_DIGEST}","expires_at":{ISSUED}}}]"#
        )),
        spliced(&format!(
            r#""password_resets":[{{"account_id":"{ALICE_ID}","code_sha256":"{KNOWN_DIGEST}","expires_at":{ISSUED},"expires_at":{ISSUED}}}]"#
        )),
        spliced(&format!(
            r#""password_resets":[],"password_resets":[{{"account_id":"{ALICE_ID}","code_sha256":"{KNOWN_DIGEST}","expires_at":{ISSUED}}}]"#
        )),
        spliced(&format!(
            r#""password_resets":[{{"account_id":"{ALICE_ID}","code_sha256":"{KNOWN_DIGEST}","expires_at":{ISSUED},"expires_at_nanos":0,"expires_at_nanos":0}}]"#
        )),
    ];
    for (index, content) in malformed.iter().enumerate() {
        assert_unusable(
            &format!("malformed resets {index}"),
            content,
            AccountStoreError::Malformed,
        );
    }

    let bounds = [
        (
            reset(BOB_ID, KNOWN_DIGEST, 0),
            UNIX_EPOCH - TICK,
            UNIX_EPOCH,
        ),
        (
            fractional_reset(BOB_ID, KNOWN_DIGEST, 0, json!(1)),
            UNIX_EPOCH,
            UNIX_EPOCH + TICK,
        ),
        (
            reset(BOB_ID, KNOWN_DIGEST, LATEST),
            instant(LATEST - 1, 999_999_900),
            instant(LATEST, 0),
        ),
        (
            fractional_reset(BOB_ID, KNOWN_DIGEST, LATEST, json!(999_999_999)),
            instant(LATEST, 999_999_900),
            instant(LATEST + 1, 0),
        ),
    ];
    for (index, (record, last_open, first_closed)) in bounds.into_iter().enumerate() {
        let dir = written(&with_resets(legacy(), json!([record])).to_string());
        let store = store_in(dir.path());
        assert_eq!(
            holder(&store, KNOWN_CODE, last_open).as_deref(),
            Some("Bob"),
            "bound {index}"
        );
        assert_eq!(
            holder(&store, KNOWN_CODE, first_closed),
            None,
            "bound {index}"
        );
    }
}

#[test]
fn each_account_holds_at_most_one_outstanding_reset() {
    let other = digest(OTHER_CODE);
    let expired = digest("an expired code");
    let duplicated = [
        json!([
            reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY),
            reset(BOB_ID, &other, ISSUED + DAY)
        ]),
        json!([
            reset(BOB_ID, &other, ISSUED + DAY),
            reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY)
        ]),
        json!([
            reset(BOB_ID, &expired, 7),
            reset(ALICE_ID, &other, ISSUED + DAY),
            fractional_reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY, json!(1))
        ]),
        json!([
            fractional_reset(ALICE_ID, KNOWN_DIGEST, ISSUED + DAY, json!(5)),
            fractional_reset(ALICE_ID, &other, ISSUED + DAY, json!(5))
        ]),
    ];
    for (index, records) in duplicated.into_iter().enumerate() {
        assert_unusable(
            &format!("duplicated account {index}"),
            &with_resets(legacy(), records).to_string(),
            AccountStoreError::Inconsistent(Inconsistency::DuplicateResetAccount),
        );
    }

    let distinct = with_resets(
        legacy(),
        json!([
            reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY),
            fractional_reset(ALICE_ID, &other, ISSUED + DAY, json!(5))
        ]),
    )
    .to_string();
    let dir = written(&distinct);
    let store = store_in(dir.path());
    assert_eq!(
        holder(&store, KNOWN_CODE, at(ISSUED)).as_deref(),
        Some("Bob")
    );
    assert_eq!(
        holder(&store, OTHER_CODE, at(ISSUED)).as_deref(),
        Some("Alice")
    );
    assert!(
        bytes(dir.path()) == distinct.as_bytes(),
        "inspecting distinct accounts changed the stored bytes"
    );
}

#[test]
fn updates_refuse_invalid_or_ambiguous_deadlines_and_keep_the_stored_bytes() {
    let cases = [
        (
            "a fraction of a whole second",
            json!([fractional_reset(
                BOB_ID,
                KNOWN_DIGEST,
                ISSUED + DAY,
                json!(1_000_000_000)
            )]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            "an unrepresentable deadline",
            json!([fractional_reset(
                BOB_ID,
                KNOWN_DIGEST,
                u64::MAX,
                json!(999_999_999)
            )]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            "a deadline after the supported range",
            json!([reset(BOB_ID, KNOWN_DIGEST, LATEST + 1)]),
            Inconsistency::InvalidResetExpiry,
        ),
        (
            "two links for one account",
            json!([
                reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY),
                reset(BOB_ID, &digest(OTHER_CODE), ISSUED + DAY)
            ]),
            Inconsistency::DuplicateResetAccount,
        ),
    ];
    for (case, records, problem) in cases {
        let content = with_resets(legacy(), records).to_string();
        let dir = written(&content);
        let store = store_in(dir.path());
        let expected = AccountStoreError::Inconsistent(problem);
        for account in [ALICE_ID, BOB_ID] {
            assert_eq!(
                store
                    .publish_reset(
                        &id(account),
                        digest("a replacement code"),
                        Duration::from_secs(ISSUED + DAY),
                    )
                    .err(),
                Some(ResetLinkError::Store(expected)),
                "{case}: {account}"
            );
        }
        assert_eq!(
            store.sign_in("Alice", PASSWORD).err(),
            Some(SignInError::Store(expected)),
            "{case}"
        );
        assert_eq!(published(&store), 0, "{case}");
        assert!(
            bytes(dir.path()) == content.as_bytes(),
            "{case}: a refused update changed the stored bytes"
        );
    }
}

#[test]
fn older_stores_keep_omitting_reset_records_when_unrelated_operations_write() {
    for (case, content) in [
        ("legacy", legacy().to_string()),
        (
            "empty collection",
            with_resets(legacy(), json!([])).to_string(),
        ),
    ] {
        let dir = written(&content);
        let store = store_in(dir.path());
        assert_eq!(
            store.state().map(|state| state.accounts().len()),
            Ok(2),
            "{case}"
        );
        assert_eq!(holder(&store, KNOWN_CODE, at(ISSUED)), None, "{case}");
        let token = session_token(&store, "Bob", BOB_PASSWORD);
        assert!(
            persisted(dir.path()).get("password_resets").is_none(),
            "{case}: a sign-in wrote a reset collection"
        );
        store
            .sign_out(&token)
            .unwrap_or_else(|error| panic!("{case}: signing out failed: {error:?}"));
        assert!(
            persisted(dir.path()) == legacy(),
            "{case}: signing out left more than the legacy document"
        );
    }

    let dir = TempDir::new().unwrap();
    let store = store_in(dir.path());
    store
        .bootstrap_first_admin_session("Alice", PASSWORD)
        .unwrap_or_else(|error| panic!("bootstrapping failed: {error:?}"));
    assert!(persisted(dir.path()).get("password_resets").is_none());
}

#[test]
fn session_writes_keep_outstanding_reset_links() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let code = issued(&store, BOB_ID, at(ISSUED));
    let record = persisted(dir.path())["password_resets"].clone();
    let token = session_token(&store, "Bob", BOB_PASSWORD);
    let other = session_token(&store, "Bob", BOB_PASSWORD);
    store
        .sign_out(&token)
        .unwrap_or_else(|error| panic!("signing out failed: {error:?}"));
    assert_eq!(store.revoke_account_sessions(&id(BOB_ID)), Ok(1));
    assert_eq!(session_holder(&store, &other), None);
    assert!(
        persisted(dir.path())["password_resets"] == record,
        "a session write changed the reset records"
    );
    assert_eq!(
        holder(&store_in(dir.path()), code.as_str(), at(ISSUED + 1)).as_deref(),
        Some("Bob")
    );
}

#[test]
fn issuance_refuses_an_expiry_the_clock_cannot_represent_before_touching_the_store() {
    let content = legacy().to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    let just_too_late = instant(LATEST + 1 - DAY, 0);
    let too_late = instant(LATEST, 0);
    let too_early = UNIX_EPOCH - Duration::from_secs(DAY + 1);
    let just_too_early = UNIX_EPOCH - Duration::from_secs(DAY) - TICK;
    for now in [just_too_late, too_late, too_early, just_too_early] {
        assert_eq!(issue_refused(&store, ALICE_ID, now), ResetLinkError::Clock);
    }
    assert_eq!(names(dir.path()), [FILE]);
    assert!(
        bytes(dir.path()) == content.as_bytes(),
        "a refused clock changed the store"
    );
    let earliest = issued(&store, ALICE_ID, UNIX_EPOCH - Duration::from_secs(DAY));
    assert_eq!(
        persisted(dir.path())["password_resets"][0]["expires_at"],
        json!(0)
    );
    assert_eq!(holder(&store, earliest.as_str(), UNIX_EPOCH), None);

    let latest = issued(&store, BOB_ID, instant(LATEST - DAY, 999_999_900));
    assert!(
        persisted(dir.path())["password_resets"][1]
            == fractional_reset(BOB_ID, &digest(latest.as_str()), LATEST, json!(999_999_900)),
        "the latest issuance does not hold the end of the supported range"
    );
    assert_eq!(
        holder(&store, latest.as_str(), instant(LATEST, 999_999_800)).as_deref(),
        Some("Bob")
    );
    assert_eq!(
        holder(&store, latest.as_str(), instant(LATEST, 999_999_900)),
        None
    );
}

#[test]
fn reset_values_and_errors_reveal_no_secrets() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let code = issued(&store, BOB_ID, at(ISSUED));
    let stored_digest = digest(code.as_str());
    let at_rest = String::from_utf8(bytes(dir.path())).unwrap();
    assert!(
        !at_rest.contains(code.as_str()),
        "the raw code is stored at rest"
    );
    assert!(
        at_rest.contains(&stored_digest),
        "the code digest is not stored"
    );
    let lock = fs::read(dir.path().join(LOCK)).unwrap();
    assert!(lock.is_empty(), "the lock file holds data");

    let link = store
        .inspect_reset_link(code.as_str(), at(ISSUED))
        .unwrap_or_else(|error| panic!("inspecting failed: {error:?}"));
    let errors = [
        ResetLinkError::Disabled,
        ResetLinkError::UnknownAccount,
        ResetLinkError::Clock,
        ResetLinkError::Randomness,
        ResetLinkError::Store(AccountStoreError::Malformed),
    ];
    let mut rendered = vec![format!("{code:?}"), format!("{link:?}")];
    for error in errors {
        rendered.push(format!("{error:?}"));
        rendered.push(error.to_string());
    }
    for (index, text) in rendered.iter().enumerate() {
        for secret in [code.as_str(), stored_digest.as_str(), "code_sha256"] {
            assert!(
                !text.contains(secret),
                "rendered value {index} reveals a secret"
            );
        }
    }
    assert_eq!(format!("{code:?}"), "ResetCode(..)");
}

#[test]
fn reset_errors_describe_the_failure_and_keep_store_distinctions() {
    let inconsistent = |problem| AccountStoreError::Inconsistent(problem).to_string();
    let cases = [
        (
            ResetLinkError::Disabled.to_string(),
            "multi-user accounts are not enabled",
        ),
        (
            ResetLinkError::UnknownAccount.to_string(),
            "the account does not exist",
        ),
        (
            ResetLinkError::Unavailable.to_string(),
            "the password reset link is unavailable",
        ),
        (
            ResetLinkError::Password(PasswordError::TooShort).to_string(),
            "password must be at least 8 characters long",
        ),
        (
            ResetLinkError::Clock.to_string(),
            "the reset link expiry cannot be represented",
        ),
        (
            ResetLinkError::Randomness.to_string(),
            "secure randomness is unavailable",
        ),
        (
            ResetLinkError::Store(AccountStoreError::Malformed).to_string(),
            "account store file is malformed",
        ),
        (
            inconsistent(Inconsistency::InvalidResetDigest),
            "account store is inconsistent: a password reset code digest is invalid",
        ),
        (
            inconsistent(Inconsistency::InvalidResetExpiry),
            "account store is inconsistent: a password reset expiry is invalid",
        ),
        (
            inconsistent(Inconsistency::DuplicateResetDigest),
            "account store is inconsistent: password reset code digests are not unique",
        ),
        (
            inconsistent(Inconsistency::DuplicateResetAccount),
            "account store is inconsistent: an account has more than one password reset",
        ),
        (
            inconsistent(Inconsistency::UnknownResetAccount),
            "account store is inconsistent: a password reset account does not exist",
        ),
    ];
    for (rendered, expected) in cases {
        assert_eq!(rendered, expected);
    }

    let kind = std::io::ErrorKind::Other;
    assert_eq!(
        ResetLinkError::from(StoreFileError::Corrupt),
        ResetLinkError::Store(AccountStoreError::Malformed)
    );
    assert_eq!(
        ResetLinkError::from(StoreFileError::Unsynced(kind)),
        ResetLinkError::Store(AccountStoreError::Unsynced(kind))
    );
    assert_eq!(
        ResetLinkError::from(StoreFileError::Locking(kind)),
        ResetLinkError::Store(AccountStoreError::Storage(StorageError(
            StoreFileError::Locking(kind)
        )))
    );
}

#[test]
fn concurrent_issuances_and_sign_ins_all_commit_with_one_link_per_account() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let (codes, tokens) = thread::scope(|scope| {
        let issuers: Vec<_> = [ALICE_ID, BOB_ID]
            .into_iter()
            .cycle()
            .take(8)
            .map(|account| {
                let store = &store;
                scope.spawn(move || {
                    let code = store
                        .issue_reset_link(&id(account), at(ISSUED))
                        .unwrap_or_else(|error| panic!("issuing failed: {error:?}"));
                    (account, code)
                })
            })
            .collect();
        let signers: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| session_token(&store, "Alice", PASSWORD)))
            .collect();
        let codes: Vec<(&str, ResetCode)> = issuers
            .into_iter()
            .map(|issuer| issuer.join().unwrap())
            .collect();
        let tokens: Vec<String> = signers
            .into_iter()
            .map(|signer| signer.join().unwrap())
            .collect();
        (codes, tokens)
    });
    assert_eq!(published(&store), 12);
    let reopened = store_in(dir.path());
    for (account, username) in [(ALICE_ID, "Alice"), (BOB_ID, "Bob")] {
        let usable: Vec<Option<String>> = codes
            .iter()
            .filter(|(owner, _)| *owner == account)
            .map(|(_, code)| holder(&reopened, code.as_str(), at(ISSUED)))
            .collect();
        assert_eq!(usable.len(), 4, "{username}");
        assert_eq!(
            usable.iter().filter(|holder| holder.is_some()).count(),
            1,
            "{username}: exactly one link survives"
        );
        assert!(usable
            .iter()
            .flatten()
            .all(|holder| holder.as_str() == username));
    }
    let stored = persisted(dir.path());
    assert_eq!(stored["password_resets"].as_array().map(Vec::len), Some(2));
    assert_eq!(stored["browser_sessions"].as_array().map(Vec::len), Some(4));
    for token in &tokens {
        assert_eq!(session_holder(&reopened, token).as_deref(), Some("Alice"));
    }
}

#[test]
fn a_redeemed_link_replaces_the_password_and_signs_out_only_that_account() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let bob_tokens = [
        session_token(&store, "Bob", BOB_PASSWORD),
        session_token(&store, "bob", BOB_PASSWORD),
    ];
    let alice_token = session_token(&store, "Alice", PASSWORD);
    let alice_code = issued(&store, ALICE_ID, at(ISSUED));
    let bob_code = issued(&store, BOB_ID, at(ISSUED));
    let before = persisted(dir.path());

    let account = redeemed(
        &store,
        bob_code.as_str(),
        NEW_PASSWORD,
        at(ISSUED + DAY / 2),
    );
    assert_eq!(account, id(BOB_ID));

    let stored = persisted(dir.path());
    assert_ne!(bob_verifier(&stored), bob_verifier(&before));
    assert_eq!(
        verify_password(NEW_PASSWORD, bob_verifier(&stored)),
        Ok(true)
    );
    assert_eq!(
        verify_password(BOB_PASSWORD, bob_verifier(&stored)),
        Ok(false)
    );
    let expected = edited(before, |doc| {
        doc["accounts"][1]["password_hash"] = json!(bob_verifier(&stored));
        doc["password_resets"] =
            json!([reset(ALICE_ID, &digest(alice_code.as_str()), ISSUED + DAY)]);
        doc["browser_sessions"] = json!([session(ALICE_ID, &alice_token)]);
    });
    assert!(
        stored == expected,
        "the redemption changed more than Bob's verifier, link and sessions"
    );

    let reopened = store_in(dir.path());
    for token in &bob_tokens {
        assert_eq!(session_holder(&reopened, token), None);
    }
    assert_eq!(
        session_holder(&reopened, &alice_token).as_deref(),
        Some("Alice")
    );
    assert_eq!(holder(&reopened, bob_code.as_str(), at(ISSUED)), None);
    assert_eq!(
        holder(&reopened, alice_code.as_str(), at(ISSUED)).as_deref(),
        Some("Alice")
    );
    assert!(!signs_in(&reopened, "Bob", BOB_PASSWORD));
    assert!(!signs_in(&reopened, "Alice", NEW_PASSWORD));
    assert!(signs_in(&reopened, "Bob", NEW_PASSWORD));
    assert!(signs_in(&reopened, "Alice", PASSWORD));
}

#[test]
fn a_link_is_redeemed_once_and_later_attempts_change_nothing() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let code = issued(&store, BOB_ID, at(ISSUED));
    let token = session_token(&store, "Bob", BOB_PASSWORD);
    redeemed(&store, code.as_str(), NEW_PASSWORD, at(ISSUED));

    let stored = persisted(dir.path());
    let expected = edited(legacy(), |doc| {
        doc["accounts"][1]["password_hash"] = json!(bob_verifier(&stored))
    });
    assert!(
        stored == expected,
        "the redeemed store does not return to the accounts document"
    );
    let after = bytes(dir.path());
    let reopened = store_in(dir.path());
    for store in [&store, &reopened] {
        for password in [NEW_PASSWORD, BOB_PASSWORD, "yet another passphrase", ""] {
            assert_eq!(
                redeem_refused(store, code.as_str(), password, at(ISSUED)),
                ResetLinkError::Unavailable
            );
            assert!(
                bytes(dir.path()) == after,
                "a repeated redemption changed the store"
            );
        }
    }
    assert_eq!(session_holder(&reopened, &token), None);
    assert!(signs_in(&reopened, "Bob", NEW_PASSWORD));
}

#[test]
fn concurrent_redemptions_of_one_link_have_exactly_one_winner() {
    const CONTENDERS: usize = 6;
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let code = issued(&store, BOB_ID, at(ISSUED));
    let bob_token = session_token(&store, "Bob", BOB_PASSWORD);
    let passwords: Vec<String> = (0..CONTENDERS)
        .map(|index| format!("contender passphrase {index}"))
        .collect();
    let barrier = Barrier::new(CONTENDERS + 2);
    let (outcomes, alice_tokens) = thread::scope(|scope| {
        let contenders: Vec<_> = passwords
            .iter()
            .map(|password| {
                let (store, barrier, code) = (&store, &barrier, &code);
                scope.spawn(move || {
                    barrier.wait();
                    store.reset_password(code.as_str(), password, at(ISSUED))
                })
            })
            .collect();
        let signers: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    session_token(&store, "Alice", PASSWORD)
                })
            })
            .collect();
        let outcomes: Vec<Result<AccountId, ResetLinkError>> = contenders
            .into_iter()
            .map(|contender| contender.join().unwrap())
            .collect();
        let tokens: Vec<String> = signers
            .into_iter()
            .map(|signer| signer.join().unwrap())
            .collect();
        (outcomes, tokens)
    });
    let winners: Vec<usize> = (0..CONTENDERS)
        .filter(|index| outcomes[*index].is_ok())
        .collect();
    assert_eq!(winners.len(), 1, "{outcomes:?}");
    for (index, outcome) in outcomes.iter().enumerate() {
        match outcome {
            Ok(account) => assert_eq!(*account, id(BOB_ID)),
            Err(error) => assert_eq!(*error, ResetLinkError::Unavailable, "contender {index}"),
        }
    }
    assert_eq!(published(&store), 5);

    let reopened = store_in(dir.path());
    assert_eq!(session_holder(&reopened, &bob_token), None);
    for token in &alice_tokens {
        assert_eq!(session_holder(&reopened, token).as_deref(), Some("Alice"));
    }
    assert_eq!(holder(&reopened, code.as_str(), at(ISSUED)), None);
    assert!(!signs_in(&reopened, "Bob", BOB_PASSWORD));
    for (index, password) in passwords.iter().enumerate() {
        assert_eq!(
            signs_in(&reopened, "Bob", password),
            index == winners[0],
            "contender {index}"
        );
    }
}

#[test]
fn redemption_ends_exactly_at_the_deadline() {
    for fraction in [0, 750_000_100] {
        let dir = written(&legacy().to_string());
        let store = store_in(dir.path());
        let now = instant(ISSUED, fraction);
        let deadline = now + Duration::from_secs(DAY);
        let code = issued(&store, BOB_ID, now);
        let content = bytes(dir.path());
        for late in [deadline, deadline + TICK, at(ISSUED + 30 * DAY)] {
            assert_eq!(
                redeem_refused(&store, code.as_str(), NEW_PASSWORD, late),
                ResetLinkError::Unavailable,
                "fraction {fraction}"
            );
            assert!(
                bytes(dir.path()) == content,
                "fraction {fraction}: an expired redemption changed the store"
            );
        }
        redeemed(&store, code.as_str(), NEW_PASSWORD, deadline - TICK);
        assert!(signs_in(&store_in(dir.path()), "Bob", NEW_PASSWORD));
    }

    let finer = fractional_reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY, json!(999_999_999));
    let content = with_resets(legacy(), json!([finer])).to_string();
    let dir = written(&content);
    let store = store_in(dir.path());
    assert_eq!(
        redeem_refused(&store, KNOWN_CODE, NEW_PASSWORD, at(ISSUED + DAY + 1)),
        ResetLinkError::Unavailable
    );
    assert!(bytes(dir.path()) == content.as_bytes());
    assert_eq!(names(dir.path()), [FILE]);
    redeemed(
        &store,
        KNOWN_CODE,
        NEW_PASSWORD,
        instant(ISSUED + DAY, 999_999_900),
    );
    assert!(persisted(dir.path()).get("password_resets").is_none());
}

#[test]
fn a_replaced_link_is_unavailable_and_its_replacement_redeems() {
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let first = issued(&store, BOB_ID, at(ISSUED));
    let second = issued(&store, BOB_ID, at(ISSUED + 60));
    let content = bytes(dir.path());
    assert_eq!(
        redeem_refused(&store, first.as_str(), NEW_PASSWORD, at(ISSUED + 120)),
        ResetLinkError::Unavailable
    );
    assert!(
        bytes(dir.path()) == content,
        "a replaced link changed the store"
    );
    assert_eq!(
        redeemed(&store, second.as_str(), NEW_PASSWORD, at(ISSUED + 120)),
        id(BOB_ID)
    );
    assert_eq!(
        redeem_refused(
            &store,
            first.as_str(),
            "the first link's password",
            at(ISSUED + 120)
        ),
        ResetLinkError::Unavailable
    );
    assert!(signs_in(&store_in(dir.path()), "Bob", NEW_PASSWORD));
}

#[test]
fn refused_redemptions_keep_the_stored_bytes_and_the_link() {
    let seeded = |mode: &str| {
        edited(document(mode), |doc| {
            doc["browser_sessions"] = json!([session(BOB_ID, BOB_TOKEN)]);
            doc["password_resets"] = json!([reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY)]);
        })
        .to_string()
    };
    let disabled = seeded("off");
    let dir = written(&disabled);
    let store = store_in(dir.path());
    assert_eq!(
        redeem_refused(&store, KNOWN_CODE, NEW_PASSWORD, at(ISSUED)),
        ResetLinkError::Unavailable
    );
    assert!(bytes(dir.path()) == disabled.as_bytes());
    assert_eq!(names(dir.path()), [FILE]);

    let content = seeded("on");
    let dir = written(&content);
    let store = store_in(dir.path());
    let unknown = [
        OTHER_CODE.to_owned(),
        String::new(),
        KNOWN_DIGEST.to_owned(),
        BOB_TOKEN.to_owned(),
        KNOWN_CODE.to_uppercase(),
        format!(" {KNOWN_CODE}"),
        format!("{KNOWN_CODE}\n"),
        KNOWN_CODE[..63].to_owned(),
        format!("{KNOWN_CODE}0"),
    ];
    for code in &unknown {
        assert_eq!(
            redeem_refused(&store, code, NEW_PASSWORD, at(ISSUED)),
            ResetLinkError::Unavailable,
            "{code:?}"
        );
    }
    let too_short = ["", "seven77", "пароль1", "ééééééé", "🔑🔑🔑🔑🔑🔑🔑"];
    for password in too_short {
        assert_eq!(
            redeem_refused(&store, KNOWN_CODE, password, at(ISSUED)),
            ResetLinkError::Password(PasswordError::TooShort),
            "{password:?}"
        );
    }
    assert!(
        bytes(dir.path()) == content.as_bytes(),
        "a refused redemption changed the store"
    );
    assert_eq!(names(dir.path()), [FILE]);
    assert_eq!(
        holder(&store, KNOWN_CODE, at(ISSUED)).as_deref(),
        Some("Bob")
    );
    assert_eq!(session_holder(&store, BOB_TOKEN).as_deref(), Some("Bob"));

    redeemed(&store, KNOWN_CODE, "пароль12", at(ISSUED));
    assert_eq!(session_holder(&store, BOB_TOKEN), None);
    assert!(signs_in(&store_in(dir.path()), "Bob", "пароль12"));
}

#[test]
fn a_stale_redemption_precheck_is_rechecked_under_the_lock() {
    let content = edited(legacy(), |doc| {
        doc["browser_sessions"] = json!([session(BOB_ID, BOB_TOKEN)]);
        doc["password_resets"] = json!([reset(BOB_ID, KNOWN_DIGEST, ISSUED + DAY)]);
    });
    let stale: [(&str, fn(&mut Value), ResetLinkError); 8] = [
        (
            "link consumed",
            |doc| {
                doc.as_object_mut().unwrap().remove("password_resets");
            },
            ResetLinkError::Unavailable,
        ),
        (
            "link replaced",
            |doc| doc["password_resets"][0]["code_sha256"] = json!(digest(OTHER_CODE)),
            ResetLinkError::Unavailable,
        ),
        (
            "link moved to another account",
            |doc| doc["password_resets"][0]["account_id"] = json!(ALICE_ID),
            ResetLinkError::Unavailable,
        ),
        (
            "link expired",
            |doc| doc["password_resets"][0]["expires_at"] = json!(ISSUED),
            ResetLinkError::Unavailable,
        ),
        (
            "mode turned off",
            |doc| doc["mode"] = json!("off"),
            ResetLinkError::Unavailable,
        ),
        (
            "account removed",
            |doc| {
                doc["accounts"].as_array_mut().unwrap().remove(1);
                let doc = doc.as_object_mut().unwrap();
                doc.remove("password_resets");
                doc.remove("browser_sessions");
            },
            ResetLinkError::Unavailable,
        ),
        (
            "store corrupted",
            |doc| *doc = json!("not an account store"),
            ResetLinkError::Store(AccountStoreError::Malformed),
        ),
        (
            "store made inconsistent",
            |doc| doc["owner_account_id"] = json!(CAROL_ID),
            ResetLinkError::Store(AccountStoreError::Inconsistent(Inconsistency::UnknownOwner)),
        ),
    ];
    let new_verifier = verifier(NEW_PASSWORD, b"a fresh salt!!!!");
    for (case, edit, expected) in stale {
        let dir = written(&content.to_string());
        let store = store_in(dir.path());
        let changed = edited(content.clone(), edit).to_string();
        fs::write(dir.path().join(FILE), &changed).unwrap();
        assert_eq!(
            store
                .redeem(KNOWN_CODE, &id(BOB_ID), new_verifier.clone(), at(ISSUED))
                .err(),
            Some(expected),
            "{case}"
        );
        assert_eq!(published(&store), 0, "{case}");
        assert!(
            bytes(dir.path()) == changed.as_bytes(),
            "{case}: the stale redemption changed the store"
        );
    }

    let dir = written(&content.to_string());
    let store = store_in(dir.path());
    let alice_token = session_token(&store, "Alice", PASSWORD);
    store
        .redeem(KNOWN_CODE, &id(BOB_ID), new_verifier.clone(), at(ISSUED))
        .unwrap_or_else(|error| panic!("a concurrent sign-in blocked the redemption: {error:?}"));
    let expected = edited(legacy(), |doc| {
        doc["accounts"][1]["password_hash"] = json!(new_verifier);
        doc["browser_sessions"] = json!([session(ALICE_ID, &alice_token)]);
    });
    assert!(
        persisted(dir.path()) == expected,
        "the redemption lost the concurrent sign-in or kept Bob's session"
    );
}

#[test]
fn redemption_persists_and_renders_no_raw_password_or_code() {
    let short = "Zq9#xY!";
    let dir = written(&legacy().to_string());
    let store = store_in(dir.path());
    let alice_code = issued(&store, ALICE_ID, at(ISSUED));
    let code = issued(&store, BOB_ID, at(ISSUED));
    let token = session_token(&store, "Bob", BOB_PASSWORD);
    let old_verifier = bob_verifier(&persisted(dir.path())).to_owned();
    let refused_password = redeem_refused(&store, alice_code.as_str(), short, at(ISSUED));
    let account = redeemed(&store, code.as_str(), NEW_PASSWORD, at(ISSUED));
    let refused_link = redeem_refused(&store, code.as_str(), NEW_PASSWORD, at(ISSUED));

    let at_rest = String::from_utf8(bytes(dir.path())).unwrap();
    let code_digest = digest(code.as_str());
    let token_digest = digest(&token);
    for secret in [
        code.as_str(),
        &code_digest,
        NEW_PASSWORD,
        BOB_PASSWORD,
        short,
        &token,
        &token_digest,
        &old_verifier,
    ] {
        assert!(
            !at_rest.contains(secret),
            "the store keeps a secret at rest"
        );
    }
    let lock = fs::read(dir.path().join(LOCK)).unwrap();
    assert!(lock.is_empty(), "the lock file holds data");

    let rendered = [
        format!("{account:?}"),
        format!("{refused_password:?}"),
        refused_password.to_string(),
        format!("{refused_link:?}"),
        refused_link.to_string(),
    ];
    for (index, text) in rendered.iter().enumerate() {
        for secret in [
            code.as_str(),
            alice_code.as_str(),
            NEW_PASSWORD,
            short,
            &token,
        ] {
            assert!(
                !text.contains(secret),
                "rendered value {index} reveals a secret"
            );
        }
    }
}
