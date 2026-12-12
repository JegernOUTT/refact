use std::fs;
use std::sync::Barrier;
use std::thread;
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};
use tempfile::TempDir;

use crate::store_file::StoreFileError;
use crate::{
    AccountId, AccountRole, AccountStore, AccountStoreError,
    AdministrationActor::{VerifiedAccount, VerifiedHostOwner},
    AdministrationError, Invite, InviteAccess, InviteExpiry, InviteRedemption, InviteRole,
    IssuedInvite, MultiUserMode, NewSession, ProjectId, ResetLink, SignInError, StorageError,
};

const FILE: &str = "multiuser.json";
const PASSWORD: &str = "a fresh test passphrase";

fn open(dir: &TempDir) -> AccountStore {
    AccountStore::new(dir.path().join(FILE)).unwrap()
}

fn initialized() -> (TempDir, AccountStore, NewSession) {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let owner = store
        .bootstrap_first_admin_session("Alice", PASSWORD)
        .unwrap();
    (dir, store, owner)
}

fn join(store: &AccountStore, name: &str, role: InviteRole) -> InviteRedemption {
    let project = ProjectId::parse("atlas").unwrap();
    let invite = store
        .issue_invite(&project, role, 1, InviteExpiry::Never, UNIX_EPOCH)
        .unwrap();
    store
        .redeem_invite(invite.code().as_str(), &project, name, PASSWORD, UNIX_EPOCH)
        .unwrap()
}

fn provisional(store: &AccountStore, name: &str) -> InviteRedemption {
    join(store, name, InviteRole::User(InviteAccess::Everything {}))
}

fn issue_unrelated_invite(store: &AccountStore) -> (ProjectId, IssuedInvite) {
    let project = ProjectId::parse("orion").unwrap();
    let access = InviteAccess::Selected {
        keys: ["chat:plans".to_owned()].into(),
    };
    let invite = store
        .issue_invite(
            &project,
            InviteRole::User(access),
            10,
            InviteExpiry::Never,
            UNIX_EPOCH,
        )
        .unwrap();
    (project, invite)
}

fn assert_unrelated_invite(store: &AccountStore, project: &ProjectId, invite: &IssuedInvite) {
    let code = invite.code().as_str();
    let Invite::Usable(summary) = store.inspect_invite(code, project, UNIX_EPOCH).unwrap() else {
        panic!("account removal invalidated an unrelated invite");
    };
    assert_eq!(summary.id(), invite.id());
    assert_eq!(summary.project(), project);
    assert_eq!(summary.role(), AccountRole::User);
    assert_eq!(summary.uses_left(), 10);
    assert_eq!(summary.expires_at(), None);
    let wrong_project = ProjectId::parse("atlas").unwrap();
    assert!(matches!(
        store
            .inspect_invite(code, &wrong_project, UNIX_EPOCH)
            .unwrap(),
        Invite::Unavailable
    ));
}

fn document(dir: &TempDir) -> Value {
    serde_json::from_slice(&fs::read(dir.path().join(FILE)).unwrap()).unwrap()
}

fn assert_session(store: &AccountStore, session: &NewSession, role: AccountRole) {
    let current = store
        .session_account(session.token().as_str())
        .unwrap()
        .unwrap();
    assert_eq!(current.id(), session.account().id());
    assert_eq!(current.role(), role);
}

#[test]
fn protected_targets_and_ineligible_actors_cannot_change_the_store() {
    use AdministrationError::{Denied, OwnerProtected, SelfTarget, UnknownAccount};
    let (dir, store, alice) = initialized();
    let bob = join(&store, "Bob", InviteRole::Admin);
    let carol = provisional(&store, "Carol");
    assert!(store
        .complete_pending_grant(carol.grant().unwrap())
        .unwrap());
    let owner = alice.account().id();
    let admin = bob.session().account().id();
    let user = carol.session().account().id();
    let unknown = AccountId::generate();
    let before = fs::read(dir.path().join(FILE)).unwrap();
    let store = open(&dir);
    for (actor, target, error) in [
        (VerifiedHostOwner, owner, OwnerProtected),
        (VerifiedAccount(admin), owner, OwnerProtected),
        (VerifiedAccount(admin), admin, SelfTarget),
        (VerifiedAccount(user), admin, Denied),
        (VerifiedAccount(&unknown), admin, Denied),
        (VerifiedHostOwner, &unknown, UnknownAccount),
    ] {
        assert_eq!(
            store.change_role(actor, target, AccountRole::User),
            Err(error)
        );
        assert_eq!(store.remove_account(actor, target), Err(error));
    }
    for id in [user, &unknown] {
        assert_eq!(
            store.set_mode(VerifiedAccount(id), MultiUserMode::Off),
            Err(Denied)
        );
    }
    assert!(store.publications.lock().unwrap().is_empty());
    assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
}

#[test]
fn role_changes_update_live_sessions_and_recheck_stale_admin_authority() {
    let (dir, store, alice) = initialized();
    let bob = join(&store, "Bob", InviteRole::Admin);
    let carol = join(&store, "Carol", InviteRole::Admin);
    let id = bob.session().account().id();
    let actor = VerifiedAccount(id);
    store.issue_reset_link(id, UNIX_EPOCH).unwrap();
    let original = document(&dir);
    let mut demoted = original.clone();
    demoted["accounts"][1]["role"] = json!("user");
    store
        .change_role(
            VerifiedAccount(carol.session().account().id()),
            id,
            AccountRole::User,
        )
        .unwrap();
    let store = open(&dir);
    assert_eq!(document(&dir), demoted);
    assert_session(&store, bob.session(), AccountRole::User);
    assert_eq!(
        store.remove_account(actor, carol.session().account().id()),
        Err(AdministrationError::Denied)
    );
    assert_eq!(
        store.set_mode(actor, MultiUserMode::Off),
        Err(AdministrationError::Denied)
    );
    store
        .change_role(
            VerifiedAccount(alice.account().id()),
            id,
            AccountRole::Admin,
        )
        .unwrap();
    assert_eq!(document(&dir), original);
    assert_session(&store, bob.session(), AccountRole::Admin);
    assert_session(&store, carol.session(), AccountRole::Admin);
}

#[test]
fn a_pending_grant_blocks_promotion_and_even_an_admin_with_pending_access_cannot_act() {
    let (dir, store, _) = initialized();
    let bob = provisional(&store, "Bob");
    let id = bob.session().account().id();
    let carol = join(&store, "Carol", InviteRole::Admin);
    let mut before = document(&dir);
    assert_eq!(
        store.change_role(VerifiedHostOwner, id, AccountRole::Admin),
        Err(AdministrationError::Provisional)
    );
    assert_eq!(document(&dir), before);
    assert!(store
        .session_account(bob.session().token().as_str())
        .unwrap()
        .is_none());
    assert!(matches!(
        store.sign_in("Bob", PASSWORD),
        Err(SignInError::Denied)
    ));

    before["accounts"][1]["role"] = json!("admin");
    fs::write(dir.path().join(FILE), before.to_string()).unwrap();
    let actor = VerifiedAccount(id);
    let target = carol.session().account().id();
    assert_eq!(
        store.change_role(actor, target, AccountRole::User),
        Err(AdministrationError::Denied)
    );
    assert_eq!(
        store.remove_account(actor, target),
        Err(AdministrationError::Denied)
    );
    assert_eq!(
        store.set_mode(actor, MultiUserMode::Off),
        Err(AdministrationError::Denied)
    );
    assert_eq!(document(&dir), before);
}

#[test]
fn provisional_removal_publishes_once_and_reopens_without_stale_intent() {
    let (dir, store, alice) = initialized();
    let other = provisional(&store, "Carol");
    let other_grant = other.grant().unwrap();
    store
        .issue_reset_link(other_grant.account(), UNIX_EPOCH)
        .unwrap();
    let (project, invite) = issue_unrelated_invite(&store);
    let kept = document(&dir);
    let bob = provisional(&store, "Bob");
    let grant = bob.grant().unwrap();
    let id = grant.account();
    let reset = store.issue_reset_link(id, UNIX_EPOCH).unwrap();
    assert_eq!(store.pending_grant(id).unwrap().as_ref(), Some(grant));
    assert_eq!(
        document(&dir)["browser_sessions"].as_array().unwrap().len(),
        3
    );

    let writer = open(&dir);
    writer.remove_account(VerifiedHostOwner, id).unwrap();
    assert_eq!(
        writer.publications.lock().unwrap().as_slice(),
        std::slice::from_ref(&kept)
    );
    let reopened = open(&dir);
    assert_eq!(document(&dir), kept);
    assert_unrelated_invite(&reopened, &project, &invite);
    assert_eq!(reopened.pending_grant(id).unwrap(), None);
    assert!(!reopened.complete_pending_grant(grant).unwrap());
    assert!(reopened
        .session_account(bob.session().token().as_str())
        .unwrap()
        .is_none());
    assert!(matches!(
        reopened
            .inspect_reset_link(reset.as_str(), UNIX_EPOCH)
            .unwrap(),
        ResetLink::Unavailable
    ));
    assert_eq!(
        reopened
            .pending_grant(other_grant.account())
            .unwrap()
            .as_ref(),
        Some(other_grant)
    );
    assert!(reopened.complete_pending_grant(other_grant).unwrap());
    assert_session(&reopened, other.session(), AccountRole::User);
    assert_session(&reopened, &alice, AccountRole::Admin);
}

#[test]
fn password_replacement_is_one_publication_and_invalidates_only_the_target_credentials() {
    let (dir, store, alice) = initialized();
    let bob = join(&store, "Bob", InviteRole::Admin);
    let second = store.sign_in("Bob", PASSWORD).unwrap();
    let id = bob.session().account().id();
    let reset = store.issue_reset_link(id, UNIX_EPOCH).unwrap();
    let kept = store
        .issue_reset_link(alice.account().id(), UNIX_EPOCH)
        .unwrap();
    for session in [bob.session(), &second] {
        assert_session(&store, session, AccountRole::Admin);
    }
    assert!(matches!(
        store.inspect_reset_link(reset.as_str(), UNIX_EPOCH).unwrap(),
        ResetLink::Usable(name) if name.as_str() == "Bob"
    ));

    let replacement = "replacement passphrase";
    let writer = open(&dir);
    writer
        .set_password(VerifiedHostOwner, id, replacement)
        .unwrap();
    assert_eq!(writer.publications.lock().unwrap().len(), 1);
    assert!(!document(&dir).to_string().contains(replacement));
    let reopened = open(&dir);
    for session in [bob.session(), &second] {
        assert!(reopened
            .session_account(session.token().as_str())
            .unwrap()
            .is_none());
    }
    assert!(matches!(
        reopened
            .inspect_reset_link(reset.as_str(), UNIX_EPOCH)
            .unwrap(),
        ResetLink::Unavailable
    ));
    assert!(matches!(
        reopened.sign_in("Bob", PASSWORD),
        Err(SignInError::Denied)
    ));
    assert_eq!(
        reopened.sign_in("Bob", replacement).unwrap().account().id(),
        id
    );
    assert_session(&reopened, &alice, AccountRole::Admin);
    assert_eq!(
        reopened.sign_in("Alice", PASSWORD).unwrap().account().id(),
        alice.account().id()
    );
    assert!(matches!(
        reopened.inspect_reset_link(kept.as_str(), UNIX_EPOCH).unwrap(),
        ResetLink::Usable(name) if name.as_str() == "Alice"
    ));
}

#[test]
fn refused_password_replacements_leave_sessions_resets_and_verifiers_untouched() {
    let (dir, store, alice) = initialized();
    let bob = provisional(&store, "Bob");
    let carol = join(&store, "Carol", InviteRole::Admin);
    let admin = carol.session().account().id();
    store.issue_reset_link(admin, UNIX_EPOCH).unwrap();
    let before = fs::read(dir.path().join(FILE)).unwrap();
    let writer = open(&dir);
    let replace = |target| writer.set_password(VerifiedHostOwner, target, "another passphrase");
    assert_eq!(
        replace(alice.account().id()),
        Err(AdministrationError::OwnerProtected)
    );
    assert_eq!(
        replace(bob.session().account().id()),
        Err(AdministrationError::Provisional)
    );
    assert_eq!(
        writer.set_password(VerifiedHostOwner, admin, "short"),
        Err(AdministrationError::Store(AccountStoreError::Password(
            crate::PasswordError::TooShort
        )))
    );
    assert_eq!(
        writer.set_password(VerifiedAccount(admin), admin, "another passphrase"),
        Err(AdministrationError::SelfTarget)
    );
    assert!(writer.publications.lock().unwrap().is_empty());
    assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
}

#[test]
fn admin_removal_revokes_all_and_only_the_target_credentials() {
    let (dir, store, alice) = initialized();
    let carol = join(&store, "Carol", InviteRole::Admin);
    let actor = VerifiedAccount(carol.session().account().id());
    let preserved = store
        .issue_reset_link(alice.account().id(), UNIX_EPOCH)
        .unwrap();
    let (project, invite) = issue_unrelated_invite(&store);
    let kept = document(&dir);
    let bob = join(&store, "Bob", InviteRole::Admin);
    let second = store.sign_in("Bob", PASSWORD).unwrap();
    let id = bob.session().account().id();
    let reset = store.issue_reset_link(id, UNIX_EPOCH).unwrap();
    for session in [bob.session(), &second] {
        assert_session(&store, session, AccountRole::Admin);
    }
    assert!(matches!(
        store
            .inspect_reset_link(reset.as_str(), UNIX_EPOCH)
            .unwrap(),
        ResetLink::Usable(_)
    ));
    store.remove_account(actor, id).unwrap();
    let reopened = open(&dir);
    assert_eq!(document(&dir), kept);
    assert_unrelated_invite(&reopened, &project, &invite);
    for session in [bob.session(), &second] {
        assert!(reopened
            .session_account(session.token().as_str())
            .unwrap()
            .is_none());
    }
    assert!(matches!(
        reopened
            .inspect_reset_link(reset.as_str(), UNIX_EPOCH)
            .unwrap(),
        ResetLink::Unavailable
    ));
    assert!(matches!(
        reopened.sign_in("Bob", PASSWORD),
        Err(SignInError::Denied)
    ));
    assert_session(&reopened, &alice, AccountRole::Admin);
    assert_session(&reopened, carol.session(), AccountRole::Admin);
    assert!(
        matches!(reopened.inspect_reset_link(preserved.as_str(), UNIX_EPOCH).unwrap(), ResetLink::Usable(name) if name.as_str() == "Alice")
    );
    let replacement = join(&reopened, "Bob", InviteRole::Admin);
    assert_ne!(replacement.session().account().id(), id);
    assert_eq!(
        store.remove_account(actor, id),
        Err(AdministrationError::UnknownAccount)
    );
}

#[test]
fn only_the_verified_host_can_reenable_and_round_trip_preserves_all_records() {
    let (dir, store, alice) = initialized();
    let bob = join(&store, "Bob", InviteRole::Admin);
    let carol = provisional(&store, "Carol");
    let admin = bob.session().account().id();
    let owner = alice.account().id();
    store.issue_reset_link(admin, UNIX_EPOCH).unwrap();
    store
        .issue_invite(
            &ProjectId::parse("atlas").unwrap(),
            InviteRole::Admin,
            10,
            InviteExpiry::Never,
            UNIX_EPOCH,
        )
        .unwrap();
    let original = document(&dir);
    let mut off = original.clone();
    off["mode"] = json!("off");

    for actor in [VerifiedAccount(admin), VerifiedHostOwner] {
        store.set_mode(actor, MultiUserMode::Off).unwrap();
        let store = open(&dir);
        assert_eq!(document(&dir), off);
        let (state, account) = store
            .state_with_session(Some(alice.token().as_str()))
            .unwrap();
        assert_eq!(state.mode(), MultiUserMode::Off);
        assert_eq!(state.owner(), Some(owner));
        assert!(account.is_none());
        assert!(matches!(
            store.sign_in("Bob", PASSWORD),
            Err(SignInError::Denied)
        ));
        assert_eq!(
            store.remove_account(VerifiedHostOwner, admin),
            Err(AdministrationError::Disabled)
        );
        assert_eq!(
            store.change_role(VerifiedHostOwner, admin, AccountRole::User),
            Err(AdministrationError::Disabled)
        );
        for account in [admin, owner] {
            assert_eq!(
                store.set_mode(VerifiedAccount(account), MultiUserMode::On),
                Err(AdministrationError::Denied)
            );
        }
        assert_eq!(document(&dir), off);
        store
            .set_mode(VerifiedHostOwner, MultiUserMode::On)
            .unwrap();
        let store = open(&dir);
        assert_eq!(document(&dir), original);
        assert_eq!(store.state().unwrap().mode(), MultiUserMode::On);
        assert_session(&store, &alice, AccountRole::Admin);
        assert_session(&store, bob.session(), AccountRole::Admin);
        assert_eq!(
            store
                .pending_grant(carol.session().account().id())
                .unwrap()
                .as_ref(),
            carol.grant()
        );
        assert!(store
            .session_account(carol.session().token().as_str())
            .unwrap()
            .is_none());
    }
}

#[test]
fn mode_changes_cannot_bypass_first_admin_setup() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    for mode in [MultiUserMode::Off, MultiUserMode::On] {
        assert_eq!(
            store.set_mode(VerifiedHostOwner, mode),
            Err(AdministrationError::Uninitialized)
        );
    }
    assert!(!dir.path().join(FILE).exists());
    assert_eq!(store.state().unwrap().mode(), MultiUserMode::Off);
    store.bootstrap_first_admin("Alice", PASSWORD).unwrap();
    assert_eq!(store.state().unwrap().mode(), MultiUserMode::On);
}

#[test]
fn concurrent_cross_demotions_leave_one_authorized_admin_and_one_denial() {
    let (dir, store, alice) = initialized();
    let bob = join(&store, "Bob", InviteRole::Admin);
    let carol = join(&store, "Carol", InviteRole::Admin);
    let b = bob.session().account().id();
    let c = carol.session().account().id();
    let barrier = Barrier::new(2);
    let demote = |actor: &AccountId, target: &AccountId| {
        let writer = open(&dir);
        barrier.wait();
        writer.change_role(VerifiedAccount(actor), target, AccountRole::User)
    };
    let outcomes = thread::scope(|scope| {
        let left = scope.spawn(|| demote(b, c));
        let right = scope.spawn(|| demote(c, b));
        (left.join().unwrap(), right.join().unwrap())
    });
    let (winner, loser) = match outcomes {
        (Ok(()), Err(AdministrationError::Denied)) => (bob, carol),
        (Err(AdministrationError::Denied), Ok(())) => (carol, bob),
        other => panic!("unexpected cross-demotion results: {other:?}"),
    };
    assert_session(&store, winner.session(), AccountRole::Admin);
    assert_session(&store, loser.session(), AccountRole::User);
    assert_session(&store, &alice, AccountRole::Admin);
}

#[test]
fn malformed_stores_and_failed_writes_are_not_reported_as_success() {
    let (dir, store, _) = initialized();
    let bob = join(&store, "Bob", InviteRole::Admin);
    let id = bob.session().account().id();
    let mutate = || {
        [
            store.change_role(VerifiedHostOwner, id, AccountRole::User),
            store.remove_account(VerifiedHostOwner, id),
            store.set_mode(VerifiedHostOwner, MultiUserMode::Off),
        ]
    };
    let path = dir.path().join(FILE);
    let original = fs::read(&path).unwrap();
    let malformed = b"{\"version\":1";
    fs::write(&path, malformed).unwrap();
    for result in mutate() {
        assert_eq!(
            result,
            Err(AdministrationError::Store(AccountStoreError::Malformed))
        );
    }
    assert_eq!(fs::read(&path).unwrap(), malformed);
    fs::write(&path, &original).unwrap();
    let lock = dir.path().join("multiuser.json.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    for result in mutate() {
        assert!(matches!(
            result,
            Err(AdministrationError::Store(AccountStoreError::Storage(
                StorageError(StoreFileError::Locking(_))
            )))
        ));
    }
    assert_eq!(fs::read(&path).unwrap(), original);
    fs::remove_dir(lock).unwrap();
    let failed = store.manage_account(VerifiedHostOwner, id, |loaded, index| {
        loaded.document.accounts[index].role = super::StoredRole::User;
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        Ok(())
    });
    assert!(matches!(
        failed,
        Err(AdministrationError::Store(AccountStoreError::Storage(
            StorageError(StoreFileError::Publishing(_))
        )))
    ));
    assert!(path.is_dir());
}
