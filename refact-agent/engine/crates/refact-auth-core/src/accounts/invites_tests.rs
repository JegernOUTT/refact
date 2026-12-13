use std::fs;
use std::path::Path;
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use argon2::{Algorithm, Argon2, Params, PasswordHasher, Version};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::{
    AccountRole, AccountStore, AccountStoreError, Inconsistency, Invite, InviteAccess, InviteError,
    InviteExpiry, InviteRole, IssuedInvite, PasswordError, PendingGrant, ProjectId, SignInError,
    UsernameError,
};

const FILE: &str = "multiuser.json";
const LOCK: &str = "multiuser.json.lock";
const PASSWORD: &str = "correct horse battery staple";
const JOIN_PASSWORD: &str = "a fresh joiner passphrase";
const ALICE_ID: &str = "0123456789abcdef0123456789abcdef";
const BOB_ID: &str = "fedcba9876543210fedcba9876543210";
const INVITE_ID: &str = "11111111111111111111111111111111";
const KNOWN_CODE: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const PROJECT: &str = "atlas";
const OTHER_PROJECT: &str = "beacon";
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

fn document(mode: &str) -> Value {
    let alice = json!({"id": ALICE_ID, "username": "Alice", "role": "admin",
        "password_hash": verifier(PASSWORD, b"alice salt bytes")});
    let bob = json!({"id": BOB_ID, "username": "Bob", "role": "user",
        "password_hash": verifier(PASSWORD, b"bob's salt bytes")});
    json!({"version": 1, "mode": mode, "owner_account_id": ALICE_ID, "accounts": [alice, bob]})
}

fn stored_invite() -> Value {
    json!({"id": INVITE_ID, "code_sha256": digest(KNOWN_CODE), "project": PROJECT,
        "role": "user", "access": {"mode": "everything"}, "uses_left": 1})
}

fn with_invite(uses_left: u32) -> Value {
    edited(document("on"), |doc| {
        doc["invites"] = json!([edited(stored_invite(), |i| i["uses_left"] = json!(uses_left))])
    })
}

fn project(value: &str) -> ProjectId {
    ProjectId::parse(value).unwrap_or_else(|| panic!("{value:?} is a valid project id"))
}

fn instant(seconds: u64, nanos: u32) -> SystemTime {
    let since_epoch = Duration::new(seconds, nanos);
    let instant = UNIX_EPOCH + since_epoch;
    assert_eq!(instant.duration_since(UNIX_EPOCH).ok(), Some(since_epoch));
    instant
}

fn edited(mut document: Value, edit: impl FnOnce(&mut Value)) -> Value {
    edit(&mut document);
    document
}

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn written(content: &Value) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join(FILE), content.to_string()).unwrap();
    dir
}

fn store_in(dir: &Path) -> AccountStore {
    AccountStore::new(dir.join(FILE)).expect("fixture store path is absolute")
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

fn published(store: &AccountStore) -> usize {
    store
        .publications
        .lock()
        .expect("the publication record is intact")
        .len()
}

fn selected(keys: &[&str]) -> InviteAccess {
    InviteAccess::Selected {
        keys: keys.iter().map(|key| key.to_string()).collect(),
    }
}

fn issue(
    store: &AccountStore,
    scope: &str,
    role: InviteRole,
    uses: u32,
    expiry: InviteExpiry,
) -> IssuedInvite {
    let before = published(store);
    let invite = store
        .issue_invite(&project(scope), role, uses, expiry, at(ISSUED))
        .unwrap_or_else(|error| panic!("issuing an invite failed: {error:?}"));
    assert_eq!(published(store), before + 1, "issuance publishes once");
    invite
}

fn issue_refused(
    store: &AccountStore,
    scope: &str,
    role: InviteRole,
    uses: u32,
    now: SystemTime,
) -> InviteError {
    let before = published(store);
    let error = store
        .issue_invite(&project(scope), role, uses, InviteExpiry::SevenDays, now)
        .expect_err("issuance must be refused");
    assert_eq!(
        published(store),
        before,
        "a refused issuance publishes nothing"
    );
    error
}

fn redeem(
    store: &AccountStore,
    code: &str,
    scope: &str,
    username: &str,
    now: SystemTime,
) -> crate::InviteRedemption {
    let before = published(store);
    let redemption = store
        .redeem_invite(code, &project(scope), username, JOIN_PASSWORD, now)
        .unwrap_or_else(|error| panic!("redeeming as {username} failed: {error:?}"));
    assert_eq!(
        published(store),
        before + 1,
        "redemption is a single publication"
    );
    redemption
}

fn refused(
    store: &AccountStore,
    code: &str,
    scope: &str,
    username: &str,
    password: &str,
    now: SystemTime,
) -> InviteError {
    let before = published(store);
    let error = store
        .redeem_invite(code, &project(scope), username, password, now)
        .expect_err("redemption must be refused");
    assert_eq!(
        published(store),
        before,
        "a refused redemption publishes nothing"
    );
    error
}

fn usable(store: &AccountStore, code: &str, scope: &str, now: SystemTime) -> Option<u32> {
    match store.inspect_invite(code, &project(scope), now).unwrap() {
        Invite::Usable(summary) => Some(summary.uses_left()),
        Invite::Unavailable => None,
    }
}

fn signs_in(store: &AccountStore, username: &str, password: &str) -> bool {
    store.sign_in(username, password).is_ok()
}

fn authenticates(store: &AccountStore, token: &str) -> bool {
    store.session_account(token).unwrap().is_some()
}

fn completed(store: &AccountStore, grant: &PendingGrant) {
    let before = published(store);
    assert!(store.complete_pending_grant(grant).unwrap());
    assert_eq!(published(store), before + 1);
}

#[test]
fn a_redeemed_user_invite_creates_a_provisional_account_with_a_durable_pending_grant() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let access = selected(&["task:0123abcd", "chat:root-chat-1"]);
    let invite = issue(
        &store,
        PROJECT,
        InviteRole::User(access.clone()),
        1,
        InviteExpiry::Never,
    );
    let redemption = redeem(
        &store,
        invite.code().as_str(),
        PROJECT,
        "Carol",
        at(ISSUED + 5),
    );
    let account = redemption.session().account().clone();
    assert_eq!(account.username().as_str(), "Carol");
    assert_eq!(account.role(), AccountRole::User);
    let grant = redemption
        .grant()
        .expect("user invites carry their starting access");
    assert_eq!(grant.account(), account.id());
    assert_eq!(grant.project(), &project(PROJECT));
    assert_eq!(grant.access(), &access);
    let token = redemption.session().token().as_str().to_owned();

    let reopened = store_in(dir.path());
    assert_eq!(
        reopened.pending_grant(account.id()).unwrap().as_ref(),
        Some(grant)
    );
    let state = reopened.state().unwrap();
    assert_eq!(state.owner().map(|id| id.as_str()), Some(ALICE_ID));
    assert_eq!(state.accounts().len(), 3);
    let stored = persisted(dir.path());
    assert!(
        stored.get("invites").is_none(),
        "a single-use invite is gone after use"
    );
    assert_eq!(
        stored["pending_grants"],
        json!([{"account_id": account.id().as_str(), "project": PROJECT,
            "access": {"mode": "selected", "keys": ["chat:root-chat-1", "task:0123abcd"]}}])
    );
    assert_eq!(
        stored["browser_sessions"],
        json!([{"account_id": account.id().as_str(), "token_sha256": digest(&token)}])
    );
    assert_eq!(stored["accounts"][2]["role"], json!("user"));
    assert_eq!(
        refused(
            &reopened,
            invite.code().as_str(),
            PROJECT,
            "Dave",
            JOIN_PASSWORD,
            at(ISSUED + 6)
        ),
        InviteError::Unavailable
    );
}

#[test]
fn a_provisional_account_authenticates_only_after_its_exact_grant_is_completed() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let invite = issue(
        &store,
        PROJECT,
        InviteRole::User(selected(&["chat:c"])),
        10,
        InviteExpiry::SevenDays,
    );
    let redemption = redeem(&store, invite.code().as_str(), PROJECT, "pia", at(ISSUED));
    let token = redemption.session().token().as_str().to_owned();
    let grant = redemption.grant().unwrap().clone();
    let other = redeem(&store, invite.code().as_str(), PROJECT, "quinn", at(ISSUED));
    let other_grant = other.grant().unwrap().clone();

    for store in [&store, &store_in(dir.path())] {
        assert!(
            !authenticates(store, &token),
            "a provisional token is refused"
        );
        assert!(store.state_with_session(Some(&token)).unwrap().1.is_none());
        assert_eq!(
            store.sign_in("pia", JOIN_PASSWORD).err(),
            Some(SignInError::Denied)
        );
        assert_eq!(
            store.sign_in("PIA", JOIN_PASSWORD).err(),
            Some(SignInError::Denied)
        );
        assert!(
            signs_in(store, "alice", PASSWORD),
            "other accounts are unaffected"
        );
    }
    let original = bytes(dir.path());
    let rewritten = |edit: fn(&mut Value)| {
        let mut stored = persisted(dir.path());
        edit(&mut stored["pending_grants"][0]);
        fs::write(dir.path().join(FILE), stored.to_string()).unwrap();
        let stale = store.pending_grant(grant.account()).unwrap().unwrap();
        fs::write(dir.path().join(FILE), &original).unwrap();
        stale
    };
    let stale_project = rewritten(|record| record["project"] = json!(OTHER_PROJECT));
    let stale_access = rewritten(|record| record["access"] = json!({"mode": "everything"}));
    assert_eq!(stale_project.account(), grant.account());
    assert_eq!(stale_project.project(), &project(OTHER_PROJECT));
    assert_eq!(stale_access.access(), &InviteAccess::Everything {});
    let foreign = written(&document("on"));
    let unchanged = bytes(dir.path());
    let before = published(&store);
    for wrong in [&stale_project, &stale_access] {
        assert!(!store.complete_pending_grant(wrong).unwrap(), "{wrong:?}");
    }
    assert!(!store_in(foreign.path())
        .complete_pending_grant(&grant)
        .unwrap());
    assert_eq!(
        published(&store),
        before,
        "a refused completion publishes nothing"
    );
    assert_eq!(bytes(dir.path()), unchanged);
    assert!(!authenticates(&store, &token));

    completed(&store, &grant);
    let reopened = store_in(dir.path());
    assert_eq!(reopened.pending_grant(grant.account()).unwrap(), None);
    let account = reopened
        .session_account(&token)
        .unwrap()
        .expect("completed sessions resolve");
    assert_eq!(account.id(), grant.account());
    assert!(signs_in(&reopened, "pia", JOIN_PASSWORD));
    assert!(!authenticates(&reopened, other.session().token().as_str()));
    assert!(!signs_in(&reopened, "quinn", JOIN_PASSWORD));
    assert_eq!(
        reopened.pending_grant(other_grant.account()).unwrap(),
        Some(other_grant.clone())
    );
    let after = bytes(dir.path());
    assert!(
        !reopened.complete_pending_grant(&grant).unwrap(),
        "completion is not repeated"
    );
    assert_eq!(bytes(dir.path()), after);
    completed(&reopened, &other_grant);
    assert!(authenticates(&reopened, other.session().token().as_str()));
    assert!(persisted(dir.path()).get("pending_grants").is_none());
}

#[test]
fn admin_invites_are_privileged_and_never_create_grant_intent() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let invite = issue(&store, PROJECT, InviteRole::Admin, 1, InviteExpiry::OneDay);
    assert!(persisted(dir.path())["invites"][0].get("access").is_none());
    let redemption = redeem(&store, invite.code().as_str(), PROJECT, "dana", at(ISSUED));
    assert_eq!(redemption.session().account().role(), AccountRole::Admin);
    assert!(redemption.grant().is_none());
    let reopened = store_in(dir.path());
    let id = redemption.session().account().id();
    assert!(reopened.pending_grant(id).unwrap().is_none());
    assert!(persisted(dir.path()).get("pending_grants").is_none());
    assert_eq!(
        reopened.state().unwrap().owner().map(|id| id.as_str()),
        Some(ALICE_ID)
    );
    let session = reopened
        .session_account(redemption.session().token().as_str())
        .unwrap()
        .expect("admin sessions are usable at once");
    assert_eq!(session.role(), AccountRole::Admin);
    assert!(signs_in(&reopened, "dana", JOIN_PASSWORD));
}

#[test]
fn a_multi_use_invite_counts_down_and_disappears_when_used_up() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let ten = issue(
        &store,
        PROJECT,
        InviteRole::User(selected(&[])),
        10,
        InviteExpiry::Never,
    );
    assert_eq!(
        usable(&store, ten.code().as_str(), PROJECT, at(ISSUED)),
        Some(10)
    );
    let dir = written(&with_invite(2));
    let store = store_in(dir.path());
    assert_eq!(usable(&store, KNOWN_CODE, PROJECT, at(ISSUED)), Some(2));
    redeem(&store, KNOWN_CODE, PROJECT, "erin", at(ISSUED));
    assert_eq!(
        usable(&store_in(dir.path()), KNOWN_CODE, PROJECT, at(ISSUED)),
        Some(1)
    );
    assert_eq!(persisted(dir.path())["invites"][0]["uses_left"], json!(1));
    redeem(&store, KNOWN_CODE, PROJECT, "frank", at(ISSUED));
    assert_eq!(usable(&store, KNOWN_CODE, PROJECT, at(ISSUED)), None);
    assert!(store
        .list_invites(&project(PROJECT), at(ISSUED))
        .unwrap()
        .is_empty());
    assert!(persisted(dir.path()).get("invites").is_none());
    let unchanged = bytes(dir.path());
    assert_eq!(
        refused(
            &store,
            KNOWN_CODE,
            PROJECT,
            "gina",
            JOIN_PASSWORD,
            at(ISSUED)
        ),
        InviteError::Unavailable
    );
    assert_eq!(bytes(dir.path()), unchanged);
    assert_eq!(store.state().unwrap().accounts().len(), 4);
}

#[test]
fn concurrent_redeemers_never_exceed_the_allowed_uses() {
    let dir = written(&with_invite(3));
    let store = store_in(dir.path());
    let barrier = Barrier::new(8);
    let scope_id = project(PROJECT);
    let results: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let (store, barrier, scope_id) = (&store, &barrier, &scope_id);
                scope.spawn(move || {
                    barrier.wait();
                    let username = format!("guest_{index}");
                    let outcome = store.redeem_invite(
                        KNOWN_CODE,
                        scope_id,
                        &username,
                        JOIN_PASSWORD,
                        at(ISSUED),
                    );
                    (username, outcome)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    let winners: Vec<_> = results
        .iter()
        .filter_map(|(username, outcome)| outcome.as_ref().ok().map(|r| (username, r)))
        .collect();
    assert_eq!(winners.len(), 3);
    for (_, outcome) in results.iter().filter(|(_, outcome)| outcome.is_err()) {
        assert_eq!(outcome.as_ref().unwrap_err(), &InviteError::Unavailable);
    }
    assert_eq!(published(&store), 3);
    let reopened = store_in(dir.path());
    assert_eq!(reopened.state().unwrap().accounts().len(), 5);
    for (username, redemption) in winners {
        assert_eq!(
            redemption.session().account().username().as_str(),
            username.as_str()
        );
        let grant = reopened
            .pending_grant(redemption.session().account().id())
            .unwrap()
            .expect("every winner's grant intent persisted");
        completed(&reopened, &grant);
        assert!(authenticates(
            &reopened,
            redemption.session().token().as_str()
        ));
    }
    let stored = persisted(dir.path());
    assert!(stored.get("invites").is_none());
    assert_eq!(stored["browser_sessions"].as_array().unwrap().len(), 3);
}

#[test]
fn concurrent_redeemers_in_independent_stores_share_one_invite_use() {
    let dir = written(&with_invite(1));
    let names = ["Coral", "Dawn", "Ember", "Fern"];
    let barrier = Barrier::new(names.len());
    let scope_id = project(PROJECT);
    let results = thread::scope(|scope| {
        let handles = names.map(|name| {
            let store = store_in(dir.path());
            let (barrier, scope_id) = (&barrier, &scope_id);
            scope.spawn(move || {
                barrier.wait();
                store.redeem_invite(KNOWN_CODE, scope_id, name, JOIN_PASSWORD, at(ISSUED))
            })
        });
        handles.map(|handle| handle.join().unwrap())
    });
    let mut winner = None;
    for (name, outcome) in names.into_iter().zip(results) {
        match outcome {
            Ok(redemption) => {
                assert!(winner.is_none(), "single-use invite was redeemed twice");
                winner = Some((name, redemption));
            }
            Err(error) => assert_eq!(error, InviteError::Unavailable, "{name}"),
        }
    }
    let (name, redemption) = winner.expect("one redemption must succeed");
    let account = redemption.session().account();
    let token = redemption.session().token().as_str();
    assert_eq!(account.username().as_str(), name);
    assert_eq!(account.role(), AccountRole::User);
    let grant = redemption.grant().unwrap();
    assert_eq!(grant.account(), account.id());
    assert_eq!(grant.project(), &scope_id);
    assert_eq!(grant.access(), &InviteAccess::Everything {});

    let reopened = store_in(dir.path());
    let (state, session) = reopened.state_with_session(Some(token)).unwrap();
    assert!(session.is_none());
    let expected = [
        (ALICE_ID, "Alice", AccountRole::Admin),
        (BOB_ID, "Bob", AccountRole::User),
        (account.id().as_str(), name, AccountRole::User),
    ];
    assert_eq!(state.accounts().len(), expected.len());
    for (id, username, role) in expected {
        let stored = state
            .accounts()
            .iter()
            .find(|a| a.id().as_str() == id)
            .unwrap();
        assert_eq!(stored.username().as_str(), username);
        assert_eq!(stored.role(), role);
    }
    assert_eq!(usable(&reopened, KNOWN_CODE, PROJECT, at(ISSUED)), None);
    assert_eq!(
        reopened
            .redeem_invite(KNOWN_CODE, &scope_id, "Gale", JOIN_PASSWORD, at(ISSUED))
            .unwrap_err(),
        InviteError::Unavailable
    );
    assert_eq!(
        reopened.pending_grant(account.id()).unwrap().as_ref(),
        Some(grant)
    );
    assert_eq!(
        reopened.sign_in(name, JOIN_PASSWORD).unwrap_err(),
        SignInError::Denied
    );
    let stored = persisted(dir.path());
    assert!(stored.get("invites").is_none());
    assert_eq!(stored["pending_grants"].as_array().unwrap().len(), 1);
    assert_eq!(
        stored["browser_sessions"],
        json!([{"account_id": account.id().as_str(), "token_sha256": digest(token)}])
    );

    assert!(reopened.complete_pending_grant(grant).unwrap());
    let ready = store_in(dir.path());
    assert_eq!(ready.pending_grant(account.id()).unwrap(), None);
    assert!(!ready.complete_pending_grant(grant).unwrap());
    let resolved = ready.session_account(token).unwrap().unwrap();
    assert_eq!(resolved.id(), account.id());
    assert_eq!(resolved.username().as_str(), name);
    assert_eq!(resolved.role(), AccountRole::User);
    let after = persisted(dir.path());
    assert!(after.get("pending_grants").is_none());
    assert_eq!(after["browser_sessions"], stored["browser_sessions"]);
    let signed_in = ready.sign_in(name, JOIN_PASSWORD).unwrap();
    assert_eq!(signed_in.account().id(), account.id());
}

#[test]
fn concurrent_redeemers_of_one_username_have_one_winner() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let invite = issue(&store, PROJECT, InviteRole::Admin, 10, InviteExpiry::Never);
    let code = invite.code().as_str().to_owned();
    let names = ["Hana", "hana", "HANA", "hAna", "hanA", "HAna"];
    let barrier = Barrier::new(names.len());
    let scope_id = project(PROJECT);
    let results: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = names
            .iter()
            .map(|name| {
                let (store, barrier, code, scope_id) = (&store, &barrier, &code, &scope_id);
                scope.spawn(move || {
                    barrier.wait();
                    store.redeem_invite(code, scope_id, name, JOIN_PASSWORD, at(ISSUED))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    assert_eq!(results.iter().filter(|outcome| outcome.is_ok()).count(), 1);
    for outcome in results.iter().filter(|outcome| outcome.is_err()) {
        assert_eq!(outcome.as_ref().unwrap_err(), &InviteError::UsernameTaken);
    }
    assert_eq!(usable(&store, &code, PROJECT, at(ISSUED)), Some(9));
    assert_eq!(store.state().unwrap().accounts().len(), 3);
}

#[test]
fn listing_reads_current_project_invites_in_stored_order_without_publishing() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let scope = project(PROJECT);
    let user = store
        .issue_invite(
            &scope,
            InviteRole::User(selected(&["chat:x"])),
            10,
            InviteExpiry::OneDay,
            instant(ISSUED, 750_000_100),
        )
        .unwrap();
    issue(&store, "Atlas", InviteRole::Admin, 1, InviteExpiry::Never);
    let admin = issue(&store, PROJECT, InviteRole::Admin, 1, InviteExpiry::Never);
    let reader = store_in(dir.path());
    let issued = reader.list_invites(&scope, at(ISSUED + 1)).unwrap();
    assert_eq!(issued.len(), 2);
    assert_eq!(issued[0].id(), user.id());
    assert_eq!(issued[0].uses_left(), 10);

    redeem(
        &store,
        user.code().as_str(),
        PROJECT,
        "carol",
        at(ISSUED + 2),
    );
    let unchanged = bytes(dir.path());
    let deadline = instant(ISSUED + DAY, 750_000_100);
    let rows = reader.list_invites(&scope, deadline - TICK).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id(), user.id());
    assert_eq!(rows[0].project(), &scope);
    assert_eq!(rows[0].role(), AccountRole::User);
    assert_eq!(rows[0].uses_left(), 9);
    assert_eq!(
        rows[0].expires_at(),
        Some(Duration::new(ISSUED + DAY, 750_000_100))
    );
    assert_eq!(rows[1].id(), admin.id());
    assert_eq!(rows[1].role(), AccountRole::Admin);
    assert_eq!(rows[1].uses_left(), 1);
    assert_eq!(rows[1].expires_at(), None);

    let active = reader.list_invites(&scope, deadline).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id(), admin.id());
    assert_eq!(bytes(dir.path()), unchanged);
    assert_eq!(published(&reader), 0);
}

#[test]
fn listing_propagates_an_unreadable_store() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(FILE)).unwrap();
    let store = store_in(dir.path());
    assert!(matches!(
        store.list_invites(&project(PROJECT), at(ISSUED)),
        Err(AccountStoreError::Storage(_))
    ));
}

#[test]
fn a_wrong_project_can_neither_inspect_nor_redeem() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let invite = issue(
        &store,
        PROJECT,
        InviteRole::User(selected(&["chat:x"])),
        1,
        InviteExpiry::Never,
    );
    let code = invite.code().as_str();
    let unchanged = bytes(dir.path());
    for scope in [OTHER_PROJECT, "Atlas", "atlas.", "atlas-", "local"] {
        assert_eq!(usable(&store, code, scope, at(ISSUED)), None, "{scope:?}");
        assert_eq!(
            refused(&store, code, scope, "ivan", JOIN_PASSWORD, at(ISSUED)),
            InviteError::Unavailable,
            "{scope:?}"
        );
    }
    assert_eq!(bytes(dir.path()), unchanged);
    let redemption = redeem(&store, code, PROJECT, "ivan", at(ISSUED));
    assert_eq!(redemption.grant().unwrap().project().as_str(), PROJECT);
}

#[test]
fn project_ids_follow_the_trusted_mount_alphabet() {
    let long = "p".repeat(129);
    for value in [
        "",
        ".",
        "..",
        "a/b",
        "a b",
        " atlas",
        "atlas ",
        "a:b",
        "é",
        "a%2f",
        long.as_str(),
    ] {
        assert_eq!(ProjectId::parse(value), None, "{value:?}");
    }
    let hex_project = digest("/home/user/project");
    let edge = "p".repeat(128);
    for value in [
        "local",
        "project-a",
        "a.b_c",
        "...",
        hex_project.as_str(),
        edge.as_str(),
    ] {
        assert_eq!(
            ProjectId::parse(value).map(|id| id.as_str().to_owned()),
            Some(value.to_owned())
        );
    }
}

#[test]
fn expiry_ends_inspection_and_redemption_exactly_at_the_deadline() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let issued = instant(ISSUED, 750_000_100);
    let week = store
        .issue_invite(
            &project(PROJECT),
            InviteRole::Admin,
            10,
            InviteExpiry::SevenDays,
            issued,
        )
        .unwrap();
    let day = store
        .issue_invite(
            &project(PROJECT),
            InviteRole::Admin,
            1,
            InviteExpiry::OneDay,
            at(ISSUED),
        )
        .unwrap();
    let lasting = issue(&store, PROJECT, InviteRole::Admin, 1, InviteExpiry::Never);
    let stored = persisted(dir.path());
    assert_eq!(stored["invites"][0]["expires_at"], json!(ISSUED + 7 * DAY));
    assert_eq!(stored["invites"][0]["expires_at_nanos"], json!(750_000_100));
    assert_eq!(stored["invites"][1]["expires_at"], json!(ISSUED + DAY));
    assert!(stored["invites"][1].get("expires_at_nanos").is_none());
    assert!(stored["invites"][2].get("expires_at").is_none());
    let reopened = store_in(dir.path());
    let week_deadline = instant(ISSUED + 7 * DAY, 750_000_100);
    match reopened
        .inspect_invite(
            week.code().as_str(),
            &project(PROJECT),
            week_deadline - TICK,
        )
        .unwrap()
    {
        Invite::Usable(summary) => {
            assert_eq!(
                summary.expires_at(),
                Some(Duration::new(ISSUED + 7 * DAY, 750_000_100))
            );
            assert_eq!(summary.role(), AccountRole::Admin);
            assert_eq!(summary.project(), &project(PROJECT));
            assert_eq!(summary.id(), week.id());
        }
        Invite::Unavailable => panic!("the invite is usable just before its deadline"),
    }
    for (code, deadline) in [
        (week.code().as_str(), week_deadline),
        (day.code().as_str(), at(ISSUED + DAY)),
    ] {
        for now in [deadline, deadline + TICK, at(ISSUED + 30 * DAY)] {
            assert_eq!(usable(&reopened, code, PROJECT, now), None);
            assert_eq!(
                refused(&reopened, code, PROJECT, "judy", JOIN_PASSWORD, now),
                InviteError::Unavailable
            );
        }
        assert_eq!(
            usable(&reopened, code, PROJECT, deadline - TICK).is_some(),
            true
        );
    }
    redeem(
        &reopened,
        day.code().as_str(),
        PROJECT,
        "judy",
        at(ISSUED + DAY) - TICK,
    );
    let far = at(LATEST);
    assert_eq!(
        usable(&reopened, lasting.code().as_str(), PROJECT, far),
        Some(1)
    );
    redeem(&reopened, lasting.code().as_str(), PROJECT, "kim", far);
}

#[test]
fn a_revoked_invite_is_unavailable_and_revocation_is_idempotent() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let revoked = issue(&store, PROJECT, InviteRole::Admin, 10, InviteExpiry::Never);
    let kept = issue(
        &store,
        PROJECT,
        InviteRole::User(selected(&[])),
        1,
        InviteExpiry::Never,
    );
    assert!(store.revoke_invite(revoked.id().as_str()).unwrap());
    let unchanged = bytes(dir.path());
    let before = published(&store);
    for id in [revoked.id().as_str(), "not-an-id", "", KNOWN_CODE] {
        assert!(!store.revoke_invite(id).unwrap(), "{id:?}");
    }
    assert_eq!(
        published(&store),
        before,
        "a no-op revocation publishes nothing"
    );
    assert_eq!(bytes(dir.path()), unchanged);
    let reopened = store_in(dir.path());
    let listed = reopened
        .list_invites(&project(PROJECT), at(ISSUED))
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id(), kept.id());
    let code = revoked.code().as_str();
    assert_eq!(usable(&reopened, code, PROJECT, at(ISSUED)), None);
    assert_eq!(
        refused(&reopened, code, PROJECT, "liam", JOIN_PASSWORD, at(ISSUED)),
        InviteError::Unavailable
    );
    let stored = persisted(dir.path());
    assert_eq!(stored["invites"].as_array().unwrap().len(), 1);
    assert_eq!(stored["invites"][0]["id"], json!(kept.id().as_str()));
    assert_eq!(
        usable(&reopened, kept.code().as_str(), PROJECT, at(ISSUED)),
        Some(1)
    );
}

#[test]
fn refused_redemptions_keep_the_stored_bytes_and_the_invite() {
    let dir = written(&with_invite(1));
    let store = store_in(dir.path());
    let unchanged = bytes(dir.path());
    for name in ["alice", "ALICE", "Bob", "bOB"] {
        assert_eq!(
            refused(&store, KNOWN_CODE, PROJECT, name, JOIN_PASSWORD, at(ISSUED)),
            InviteError::UsernameTaken,
            "{name}"
        );
    }
    for (name, expected) in [
        ("owner", UsernameError::Reserved),
        ("x", UsernameError::InvalidLength),
        ("fern-27", UsernameError::LooksLikeChatAlias),
    ] {
        assert_eq!(
            refused(&store, KNOWN_CODE, PROJECT, name, JOIN_PASSWORD, at(ISSUED)),
            InviteError::Username(expected),
            "{name}"
        );
    }
    assert_eq!(
        refused(&store, KNOWN_CODE, PROJECT, "mona", "", at(ISSUED)),
        InviteError::Password(PasswordError::TooShort)
    );
    for code in [
        KNOWN_CODE.to_uppercase(),
        digest(KNOWN_CODE),
        KNOWN_CODE[1..].to_owned(),
        format!("{KNOWN_CODE}0"),
        format!(" {KNOWN_CODE}"),
    ] {
        assert_eq!(
            refused(&store, &code, PROJECT, "alice", "", at(ISSUED)),
            InviteError::Unavailable
        );
    }
    assert_eq!(bytes(dir.path()), unchanged);
    assert!(!dir.path().join(LOCK).exists(), "nothing took the lock");
    assert_eq!(usable(&store, KNOWN_CODE, PROJECT, at(ISSUED)), Some(1));
    let redemption = store
        .redeem_invite(KNOWN_CODE, &project(PROJECT), "mona", "я", at(ISSUED))
        .unwrap();
    completed(&store, redemption.grant().unwrap());
    let login = store.sign_in("mona", "я").unwrap();
    assert_eq!(login.account().id(), redemption.session().account().id());
}

#[test]
fn off_and_uninitialized_stores_refuse_invites_without_change() {
    let empty = TempDir::new().unwrap();
    let store = store_in(empty.path());
    assert!(store
        .list_invites(&project(PROJECT), at(ISSUED))
        .unwrap()
        .is_empty());
    assert_eq!(
        issue_refused(&store, PROJECT, InviteRole::Admin, 1, at(ISSUED)),
        InviteError::Disabled
    );
    assert_eq!(usable(&store, KNOWN_CODE, PROJECT, at(ISSUED)), None);
    assert_eq!(
        refused(
            &store,
            KNOWN_CODE,
            PROJECT,
            "nina",
            JOIN_PASSWORD,
            at(ISSUED)
        ),
        InviteError::Unavailable
    );
    assert!(
        fs::read_dir(empty.path()).unwrap().next().is_none(),
        "no file is created"
    );

    let off = edited(with_invite(1), |doc| doc["mode"] = json!("off"));
    let dir = written(&off);
    let store = store_in(dir.path());
    let unchanged = bytes(dir.path());
    assert!(store
        .list_invites(&project(PROJECT), at(ISSUED))
        .unwrap()
        .is_empty());
    assert_eq!(
        issue_refused(&store, PROJECT, InviteRole::Admin, 1, at(ISSUED)),
        InviteError::Disabled
    );
    assert_eq!(usable(&store, KNOWN_CODE, PROJECT, at(ISSUED)), None);
    assert_eq!(
        refused(
            &store,
            KNOWN_CODE,
            PROJECT,
            "nina",
            JOIN_PASSWORD,
            at(ISSUED)
        ),
        InviteError::Unavailable
    );
    assert_eq!(bytes(dir.path()), unchanged);
}

#[test]
fn legacy_documents_load_unchanged_and_return_to_their_plain_form() {
    let legacy = document("on");
    let dir = written(&legacy);
    let store = store_in(dir.path());
    let token = store
        .sign_in("alice", PASSWORD)
        .unwrap()
        .token()
        .as_str()
        .to_owned();
    let invite = issue(
        &store,
        PROJECT,
        InviteRole::Admin,
        1,
        InviteExpiry::SevenDays,
    );
    assert!(store.revoke_invite(invite.id().as_str()).unwrap());
    let stored = edited(persisted(dir.path()), |doc| {
        doc.as_object_mut().unwrap().remove("browser_sessions");
    });
    assert_eq!(stored, legacy);
    assert!(authenticates(&store_in(dir.path()), &token));
}

#[test]
fn issuance_validates_role_uses_and_expiry() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let user = || InviteRole::User(InviteAccess::Everything {});
    for uses in [0, 2, 9, 11, 100, u32::MAX] {
        assert_eq!(
            issue_refused(&store, PROJECT, user(), uses, at(ISSUED)),
            InviteError::InvalidUses
        );
    }
    for key in [
        "chat:",
        "task",
        "file:x",
        "chat:a b",
        "Chat:x",
        "task:\u{7}",
        ":x",
    ] {
        assert_eq!(
            issue_refused(
                &store,
                PROJECT,
                InviteRole::User(selected(&["chat:ok", key])),
                1,
                at(ISSUED)
            ),
            InviteError::InvalidAccess,
            "{key:?}"
        );
    }
    let late = at(LATEST - 7 * DAY + 1);
    assert_eq!(
        issue_refused(&store, PROJECT, user(), 1, late),
        InviteError::Clock
    );
    assert!(persisted(dir.path()).get("invites").is_none());
    store
        .issue_invite(&project(PROJECT), user(), 1, InviteExpiry::Never, late)
        .unwrap();
    issue(
        &store,
        PROJECT,
        InviteRole::User(selected(&["chat:a:b", "task:t-1"])),
        10,
        InviteExpiry::OneDay,
    );
    assert_eq!(
        persisted(dir.path())["invites"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn no_raw_code_password_or_token_is_persisted_or_rendered() {
    let dir = written(&document("on"));
    let store = store_in(dir.path());
    let invite = issue(
        &store,
        PROJECT,
        InviteRole::User(selected(&["chat:c"])),
        10,
        InviteExpiry::Never,
    );
    let code = invite.code().as_str().to_owned();
    let redemption = redeem(&store, &code, PROJECT, "olga", at(ISSUED));
    let token = redemption.session().token().as_str().to_owned();
    let text = String::from_utf8(bytes(dir.path())).unwrap();
    for secret in [code.as_str(), token.as_str(), JOIN_PASSWORD] {
        assert!(!text.contains(secret), "the store holds a raw secret");
    }
    assert!(text.contains(&digest(&code)) && text.contains(&digest(&token)));
    assert_eq!(fs::read(dir.path().join(LOCK)).unwrap(), Vec::<u8>::new());
    let rendered = format!(
        "{invite:?} {redemption:?} {} {:?}",
        InviteError::Unavailable,
        InviteError::UsernameTaken
    );
    for secret in [code.as_str(), token.as_str(), JOIN_PASSWORD] {
        assert!(!rendered.contains(secret), "{rendered}");
    }
}

#[test]
fn stored_invites_and_pending_grants_are_validated_and_refusals_keep_bytes() {
    let invite = |edit: fn(&mut Value)| edited(stored_invite(), edit);
    let grant = |account: &str, scope: &str, access: Value| json!({"account_id": account, "project": scope, "access": access});
    let everything = json!({"mode": "everything"});
    let inconsistent = AccountStoreError::Inconsistent;
    let cases: Vec<(&str, Value, Value, AccountStoreError)> = vec![
        (
            "id",
            json!([invite(|i| i["id"] = json!("XYZ"))]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteId),
        ),
        (
            "digest",
            json!([invite(
                |i| i["code_sha256"] = json!(KNOWN_CODE.to_uppercase())
            )]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteDigest),
        ),
        (
            "project",
            json!([invite(|i| i["project"] = json!("a b"))]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteProject),
        ),
        (
            "zero uses",
            json!([invite(|i| i["uses_left"] = json!(0))]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteUses),
        ),
        (
            "many uses",
            json!([invite(|i| i["uses_left"] = json!(11))]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteUses),
        ),
        (
            "nanos only",
            json!([invite(|i| i["expires_at_nanos"] = json!(5))]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteExpiry),
        ),
        (
            "nanos",
            json!([invite(|i| {
                i["expires_at"] = json!(ISSUED);
                i["expires_at_nanos"] = json!(1_000_000_000)
            })]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteExpiry),
        ),
        (
            "late",
            json!([invite(|i| i["expires_at"] = json!(LATEST + 1))]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteExpiry),
        ),
        (
            "admin access",
            json!([invite(|i| i["role"] = json!("admin"))]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteAccess),
        ),
        (
            "user without access",
            json!([invite(|i| {
                i.as_object_mut().unwrap().remove("access");
            })]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteAccess),
        ),
        (
            "bad key",
            json!([invite(
                |i| i["access"] = json!({"mode": "selected", "keys": ["file:x"]})
            )]),
            json!([]),
            inconsistent(Inconsistency::InvalidInviteAccess),
        ),
        (
            "duplicate id",
            json!([
                stored_invite(),
                invite(|i| i["code_sha256"] = json!(digest("other")))
            ]),
            json!([]),
            inconsistent(Inconsistency::DuplicateInviteId),
        ),
        (
            "duplicate digest",
            json!([
                stored_invite(),
                invite(|i| i["id"] = json!("22222222222222222222222222222222"))
            ]),
            json!([]),
            inconsistent(Inconsistency::DuplicateInviteDigest),
        ),
        (
            "raw code field",
            json!([invite(|i| i["code"] = json!(KNOWN_CODE))]),
            json!([]),
            AccountStoreError::Malformed,
        ),
        (
            "unknown access mode",
            json!([invite(|i| i["access"] = json!({"mode": "all"}))]),
            json!([]),
            AccountStoreError::Malformed,
        ),
        (
            "grant id",
            json!([]),
            json!([grant("BAD", PROJECT, everything.clone())]),
            inconsistent(Inconsistency::InvalidAccountId),
        ),
        (
            "grant project",
            json!([]),
            json!([grant(BOB_ID, "", everything.clone())]),
            inconsistent(Inconsistency::InvalidPendingGrant),
        ),
        (
            "grant access",
            json!([]),
            json!([grant(
                BOB_ID,
                PROJECT,
                json!({"mode": "selected", "keys": ["chat:"]})
            )]),
            inconsistent(Inconsistency::InvalidPendingGrant),
        ),
        (
            "grant account",
            json!([]),
            json!([grant(INVITE_ID, PROJECT, everything.clone())]),
            inconsistent(Inconsistency::UnknownPendingGrantAccount),
        ),
        (
            "grant twice",
            json!([]),
            json!([
                grant(BOB_ID, PROJECT, everything.clone()),
                grant(BOB_ID, OTHER_PROJECT, everything.clone())
            ]),
            inconsistent(Inconsistency::DuplicatePendingGrant),
        ),
    ];
    for (case, invites, grants, expected) in cases {
        let dir = written(&edited(document("on"), |doc| {
            doc["invites"] = invites;
            doc["pending_grants"] = grants;
        }));
        let store = store_in(dir.path());
        let unchanged = bytes(dir.path());
        assert_eq!(store.state().err(), Some(expected), "{case}");
        assert_eq!(
            store.list_invites(&project(PROJECT), at(ISSUED)).err(),
            Some(expected),
            "{case}"
        );
        assert_eq!(
            store
                .inspect_invite(KNOWN_CODE, &project(PROJECT), at(ISSUED))
                .err(),
            Some(expected),
            "{case}"
        );
        assert_eq!(
            refused(&store, KNOWN_CODE, PROJECT, "sam", "", at(ISSUED)),
            InviteError::Store(expected),
            "{case}"
        );
        assert_eq!(
            issue_refused(&store, PROJECT, InviteRole::Admin, 1, at(ISSUED)),
            InviteError::Store(expected),
            "{case}"
        );
        assert_eq!(bytes(dir.path()), unchanged, "{case}");
    }
}

#[test]
fn invite_errors_describe_the_failure() {
    let cases = [
        (InviteError::Disabled, "multi-user accounts are not enabled"),
        (InviteError::InvalidUses, "the invite use count is invalid"),
        (
            InviteError::InvalidAccess,
            "the invite starting access is invalid",
        ),
        (InviteError::Unavailable, "the invite link is unavailable"),
        (InviteError::UsernameTaken, "the username is already taken"),
        (
            InviteError::Clock,
            "the invite expiry cannot be represented",
        ),
        (InviteError::Randomness, "secure randomness is unavailable"),
        (
            InviteError::Store(AccountStoreError::Inconsistent(
                Inconsistency::DuplicatePendingGrant,
            )),
            "account store is inconsistent: an account has more than one pending access grant",
        ),
    ];
    for (error, text) in cases {
        assert_eq!(error.to_string(), text);
    }
}
