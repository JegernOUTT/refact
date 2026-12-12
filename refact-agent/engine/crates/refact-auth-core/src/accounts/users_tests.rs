use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tempfile::TempDir;

use crate::{
    AccountCapabilities, AccountId, AccountRole, AccountStore, AccountStoreError,
    AdministrationActor::{VerifiedAccount, VerifiedHostOwner},
    AdministrationError, Invite, InviteAccess, InviteAccessSummary, InviteError, InviteExpiry,
    InviteRedemption, InviteRole, MultiUserMode, NewSession, ProjectId, ResetLink, UsersService,
};

const FILE: &str = "multiuser.json";
const PASSWORD: &str = "temporary test password";
const DAY: Duration = Duration::from_secs(86400);
const NONE: AccountCapabilities = AccountCapabilities {
    change_role: false,
    reset_password: false,
    remove: false,
    manage_access: false,
};

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700)
}

fn open(dir: &TempDir) -> AccountStore {
    AccountStore::new(dir.path().join(FILE)).unwrap()
}

fn setup() -> (TempDir, AccountStore, ProjectId, NewSession) {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let owner = store
        .bootstrap_first_admin_session("Alice", PASSWORD)
        .unwrap();
    (dir, store, ProjectId::parse("Atlas").unwrap(), owner)
}

fn document(dir: &TempDir) -> Value {
    serde_json::from_slice(&fs::read(dir.path().join(FILE)).unwrap()).unwrap()
}

fn join(
    store: &AccountStore,
    project: &ProjectId,
    name: &str,
    role: InviteRole,
) -> InviteRedemption {
    let host = UsersService::new(store, VerifiedHostOwner, project);
    let invite = host
        .create_invite(project, role, 1, InviteExpiry::Never, now())
        .unwrap();
    store
        .redeem_invite(invite.code().as_str(), project, name, PASSWORD, now())
        .unwrap()
}

fn user() -> InviteRole {
    InviteRole::User(InviteAccess::Everything {})
}

fn assert_signed_in(store: &AccountStore, session: &NewSession, role: AccountRole) {
    let current = store
        .session_account(session.token().as_str())
        .unwrap()
        .unwrap();
    assert_eq!(current.id(), session.account().id());
    assert_eq!(current.role(), role);
}

#[test]
fn administration_uses_current_ids_and_revokes_only_the_targets_credentials() {
    let (dir, store, project, owner) = setup();
    let bob = join(&store, &project, "Bob", user());
    assert!(store.complete_pending_grant(bob.grant().unwrap()).unwrap());
    let current = store.state().unwrap();
    let bob_id = bob.session().account().id();
    let target = current.account_id(bob_id.as_str()).unwrap();
    assert_eq!(target, bob_id);
    assert_eq!(current.account_id("Bob"), None);
    assert_eq!(current.account_id(&format!(" {}", bob_id.as_str())), None);
    let admin = UsersService::new(&store, VerifiedAccount(owner.account().id()), &project);
    let rows = admin.list_accounts().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].owner && rows[0].is_self);
    assert_eq!(rows[0].capabilities, NONE);
    assert_eq!(rows[1].account.id(), target);
    assert_eq!(rows[1].account.username().as_str(), "Bob");
    assert_eq!(rows[1].account.role(), AccountRole::User);
    assert!(!rows[1].provisional && !rows[1].owner && !rows[1].is_self);
    assert_eq!(
        rows[1].capabilities,
        AccountCapabilities {
            change_role: true,
            reset_password: true,
            remove: true,
            manage_access: true,
        }
    );
    let other = open(&dir);
    admin.change_role(target, AccountRole::Admin).unwrap();
    assert_signed_in(&other, bob.session(), AccountRole::Admin);
    let promoted = admin.list_accounts().unwrap();
    assert_eq!(promoted[1].account.role(), AccountRole::Admin);
    assert_eq!(
        promoted[1].capabilities,
        AccountCapabilities {
            manage_access: false,
            ..rows[1].capabilities
        }
    );
    let second = other.sign_in("Bob", PASSWORD).unwrap();
    let owner_reset = other.issue_reset_link(owner.account().id(), now()).unwrap();
    let first = admin.issue_reset_link(target, now()).unwrap();
    let reset = admin.issue_reset_link(target, now()).unwrap();
    assert_eq!(
        reset.expires_at,
        now().duration_since(UNIX_EPOCH).unwrap() + DAY
    );
    assert!(matches!(
        other
            .inspect_reset_link(first.code.as_str(), now())
            .unwrap(),
        ResetLink::Unavailable
    ));
    assert!(
        matches!(other.inspect_reset_link(reset.code.as_str(), now()).unwrap(), ResetLink::Usable(name) if name.as_str() == "Bob")
    );
    assert_signed_in(&other, bob.session(), AccountRole::Admin);
    assert_signed_in(&other, &second, AccountRole::Admin);
    admin.sign_out_everywhere(target).unwrap();
    for session in [bob.session(), &second] {
        assert!(other
            .session_account(session.token().as_str())
            .unwrap()
            .is_none());
    }
    assert_signed_in(&other, &owner, AccountRole::Admin);
    assert_eq!(
        &other
            .reset_password(reset.code.as_str(), "Bob's new password", now())
            .unwrap(),
        target
    );
    let replacement = other.sign_in("Bob", "Bob's new password").unwrap();
    let last = admin.issue_reset_link(target, now()).unwrap();
    let before = store.publications.lock().unwrap().len();
    admin.remove_account(target).unwrap();
    assert_eq!(store.publications.lock().unwrap().len(), before + 1);
    assert_eq!(other.state().unwrap().account_id(target.as_str()), None);
    assert!(other
        .session_account(replacement.token().as_str())
        .unwrap()
        .is_none());
    assert!(matches!(
        other.inspect_reset_link(last.code.as_str(), now()).unwrap(),
        ResetLink::Unavailable
    ));
    assert!(
        matches!(other.inspect_reset_link(owner_reset.as_str(), now()).unwrap(), ResetLink::Usable(name) if name.as_str() == "Alice")
    );
    assert_signed_in(&other, &owner, AccountRole::Admin);
    assert_eq!(
        admin.issue_reset_link(target, now()).unwrap_err(),
        AdministrationError::UnknownAccount
    );
    assert_eq!(
        admin.sign_out_everywhere(target),
        Err(AdministrationError::UnknownAccount)
    );
}

#[test]
fn account_only_administration_never_selects_a_project_or_advertises_grant_operations() {
    let (dir, store, project, owner) = setup();
    let bob = join(&store, &project, "Bob", user());
    assert!(store.complete_pending_grant(bob.grant().unwrap()).unwrap());
    let id = bob.session().account().id();
    let host = UsersService::new(&store, VerifiedHostOwner, &project);
    let invite = host
        .create_invite(&project, user(), 1, InviteExpiry::Never, now())
        .unwrap();
    let directory = UsersService::accounts_only(&store, VerifiedAccount(owner.account().id()));
    let member = directory
        .list_accounts()
        .unwrap()
        .into_iter()
        .find(|a| a.account.id() == id)
        .unwrap();
    assert!(!member.capabilities.manage_access);
    assert!(member.capabilities.reset_password);
    let before = document(&dir);
    assert_eq!(
        directory.list_invites(now()).unwrap_err(),
        AdministrationError::ProjectMismatch
    );
    assert_eq!(
        directory
            .create_invite(&project, user(), 1, InviteExpiry::Never, now())
            .unwrap_err(),
        AdministrationError::ProjectMismatch
    );
    assert_eq!(
        directory.revoke_invite(invite.id().as_str()),
        Err(AdministrationError::ProjectMismatch)
    );
    assert_eq!(
        UsersService::accounts_only(&store, VerifiedAccount(id))
            .list_accounts()
            .unwrap_err(),
        AdministrationError::Denied
    );
    assert_eq!(document(&dir), before);
    directory.sign_out_everywhere(id).unwrap();
    assert!(store
        .session_account(bob.session().token().as_str())
        .unwrap()
        .is_none());
    assert_signed_in(&store, &owner, AccountRole::Admin);
    assert_eq!(
        host.list_invites(now()).unwrap()[0].invite.id(),
        invite.id()
    );
}

#[test]
fn invites_are_bound_to_the_mount_and_lists_only_disclose_safe_summaries() {
    let (dir, store, project, owner) = setup();
    let other = ProjectId::parse("atlas").unwrap();
    let admin = UsersService::new(&store, VerifiedAccount(owner.account().id()), &project);
    let host = UsersService::new(&store, VerifiedHostOwner, &other);
    let foreign = host
        .create_invite(&other, InviteRole::Admin, 1, InviteExpiry::Never, now())
        .unwrap();
    let before = fs::read(dir.path().join(FILE)).unwrap();
    assert_eq!(
        admin
            .create_invite(&other, user(), 10, InviteExpiry::Never, now())
            .unwrap_err(),
        AdministrationError::ProjectMismatch
    );
    assert_eq!(
        admin.revoke_invite(foreign.id().as_str()),
        Err(AdministrationError::Invite(InviteError::Unavailable))
    );
    assert_eq!(
        admin
            .create_invite(&project, user(), 2, InviteExpiry::OneDay, now())
            .unwrap_err(),
        AdministrationError::Invite(InviteError::InvalidUses)
    );
    assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
    let selected = InviteRole::User(InviteAccess::Selected {
        keys: [
            "chat:sales".to_owned(),
            "task:private".to_owned(),
            "task:design".to_owned(),
        ]
        .into(),
    });
    let issued = admin
        .create_invite(&project, selected, 10, InviteExpiry::OneDay, now())
        .unwrap();
    let redemption = store
        .redeem_invite(issued.code().as_str(), &project, "Bob", PASSWORD, now())
        .unwrap();
    let id = redemption.session().account().id();
    assert!(store
        .complete_pending_grant(redemption.grant().unwrap())
        .unwrap());
    let reset = admin.issue_reset_link(id, now()).unwrap();
    let expected = document(&dir);
    let rows = admin
        .list_invites(now() + DAY - Duration::from_nanos(100))
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.invite.id(), issued.id());
    assert_eq!(row.invite.project(), &project);
    assert_eq!(row.invite.role(), AccountRole::User);
    assert_eq!(row.invite.uses_left(), 9);
    assert_eq!(
        row.invite.expires_at(),
        Some((now() + DAY).duration_since(UNIX_EPOCH).unwrap())
    );
    assert_eq!(
        row.access,
        InviteAccessSummary::Selected {
            chats: 1,
            tasks: 2
        }
    );
    assert!(admin.list_invites(now() + DAY).unwrap().is_empty());
    let accounts = admin.list_accounts().unwrap();
    let rendered = format!("{rows:?} {accounts:?} {issued:?} {reset:?}");
    for secret in [
        issued.code().as_str(),
        reset.code.as_str(),
        owner.token().as_str(),
        PASSWORD,
        "chat:sales",
        "task:private",
        expected["accounts"][0]["password_hash"].as_str().unwrap(),
        expected["browser_sessions"][0]["token_sha256"]
            .as_str()
            .unwrap(),
        expected["password_resets"][0]["code_sha256"]
            .as_str()
            .unwrap(),
        expected["invites"][1]["code_sha256"].as_str().unwrap(),
    ] {
        assert!(!rendered.contains(secret));
    }
    let stored = expected.to_string();
    assert!(!stored.contains(issued.code().as_str()));
    assert!(!stored.contains(reset.code.as_str()));
    assert_eq!(document(&dir), expected);
    admin.revoke_invite(issued.id().as_str()).unwrap();
    assert!(admin.list_invites(now()).unwrap().is_empty());
    assert!(matches!(
        store
            .inspect_invite(issued.code().as_str(), &project, now())
            .unwrap(),
        Invite::Unavailable
    ));
    admin.remove_account(id).unwrap();
    let remaining = host.list_invites(now()).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].invite.id(), foreign.id());
    assert_eq!(remaining[0].invite.expires_at(), None);
    assert_eq!(remaining[0].access, InviteAccessSummary::Everything);
    assert!(matches!(
        store
            .inspect_invite(foreign.code().as_str(), &other, now())
            .unwrap(),
        Invite::Usable(_)
    ));
}

fn assert_target_refused(
    service: &UsersService<'_>,
    target: &AccountId,
    error: AdministrationError,
) {
    assert_eq!(service.issue_reset_link(target, now()).unwrap_err(), error);
    assert_eq!(service.sign_out_everywhere(target), Err(error));
    assert_eq!(service.change_role(target, AccountRole::User), Err(error));
    if error != AdministrationError::Provisional {
        assert_eq!(service.remove_account(target), Err(error));
    }
}

#[test]
fn owner_self_and_pending_capabilities_match_the_enforced_mutation_policy() {
    let (dir, store, project, owner) = setup();
    let bob = join(&store, &project, "Bob", InviteRole::Admin);
    let carol = join(&store, &project, "Carol", user());
    let actor = bob.session().account().id();
    let pending = carol.session().account().id();
    let service = UsersService::new(&store, VerifiedAccount(actor), &project);
    let before = fs::read(dir.path().join(FILE)).unwrap();
    let rows = service.list_accounts().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows[0].owner && !rows[0].is_self);
    assert!(rows[1].is_self && !rows[1].owner);
    assert!(rows[2].provisional && !rows[2].is_self && !rows[2].owner);
    assert_eq!(rows[0].capabilities, NONE);
    assert_eq!(rows[1].capabilities, NONE);
    assert_eq!(
        rows[2].capabilities,
        AccountCapabilities {
            remove: true,
            ..NONE
        }
    );
    assert_target_refused(
        &service,
        owner.account().id(),
        AdministrationError::OwnerProtected,
    );
    assert_target_refused(&service, actor, AdministrationError::SelfTarget);
    assert_target_refused(&service, pending, AdministrationError::Provisional);
    assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
    assert_eq!(
        store.pending_grant(pending).unwrap().as_ref(),
        carol.grant()
    );
    service.remove_account(pending).unwrap();
    let reopened = open(&dir);
    assert!(reopened.pending_grant(pending).unwrap().is_none());
    assert_eq!(service.list_accounts().unwrap().len(), 2);
    assert_signed_in(&reopened, bob.session(), AccountRole::Admin);
    assert_signed_in(&reopened, &owner, AccountRole::Admin);
}

fn assert_actor_refused(
    service: &UsersService<'_>,
    project: &ProjectId,
    target: &AccountId,
    invite: &str,
    error: AdministrationError,
) {
    assert_eq!(service.list_accounts().unwrap_err(), error);
    assert_eq!(service.list_invites(now()).unwrap_err(), error);
    assert_eq!(
        service
            .create_invite(project, user(), 1, InviteExpiry::OneDay, now())
            .unwrap_err(),
        error
    );
    assert_eq!(service.revoke_invite(invite), Err(error));
    assert_target_refused(service, target, error);
    assert_eq!(service.set_mode(MultiUserMode::Off), Err(error));
}

#[test]
fn authority_is_not_cached_across_demotion_removal_or_pending_access() {
    let (dir, store, project, _) = setup();
    let bob = join(&store, &project, "Bob", user());
    let carol = join(&store, &project, "Carol", InviteRole::Admin);
    let actor = bob.session().account().id();
    let target = carol.session().account().id();
    let service = UsersService::new(&store, VerifiedAccount(actor), &project);
    let writer = open(&dir);
    let host = UsersService::new(&writer, VerifiedHostOwner, &project);
    let issued = host
        .create_invite(&project, user(), 10, InviteExpiry::Never, now())
        .unwrap();
    let refused = || {
        let before = fs::read(dir.path().join(FILE)).unwrap();
        assert_actor_refused(
            &service,
            &project,
            target,
            issued.id().as_str(),
            AdministrationError::Denied,
        );
        assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
    };
    let mut pending_admin = document(&dir);
    pending_admin["accounts"][1]["role"] = json!("admin");
    fs::write(dir.path().join(FILE), pending_admin.to_string()).unwrap();
    refused();
    assert!(writer.complete_pending_grant(bob.grant().unwrap()).unwrap());
    assert_eq!(service.list_accounts().unwrap().len(), 3);
    assert_eq!(
        service.list_invites(now()).unwrap()[0].invite.id(),
        issued.id()
    );
    host.change_role(actor, AccountRole::User).unwrap();
    assert_signed_in(&store, bob.session(), AccountRole::User);
    refused();
    host.change_role(actor, AccountRole::Admin).unwrap();
    assert_eq!(service.list_accounts().unwrap().len(), 3);
    host.remove_account(actor).unwrap();
    refused();
    assert_signed_in(&store, carol.session(), AccountRole::Admin);
}

#[test]
fn invite_issuance_rechecks_authority_after_the_preflight_read() {
    let (dir, store, project, _) = setup();
    let bob = join(&store, &project, "Bob", InviteRole::Admin);
    let id = bob.session().account().id();
    let mut demoted = document(&dir);
    demoted["accounts"][1]["role"] = json!("user");
    let result =
        store.issue_invite_checked(&project, user(), 10, InviteExpiry::Never, now(), |loaded| {
            loaded.require_administrator(VerifiedAccount(id))?;
            fs::write(dir.path().join(FILE), demoted.to_string()).unwrap();
            Ok::<_, AdministrationError>(())
        });
    assert_eq!(result.unwrap_err(), AdministrationError::Denied);
    assert_signed_in(&store, bob.session(), AccountRole::User);
    assert!(store.list_invites(&project, now()).unwrap().is_empty());
}

#[test]
fn disabling_preserves_all_records_and_only_the_verified_host_can_reenable() {
    let (dir, store, project, owner) = setup();
    let bob = join(&store, &project, "Bob", InviteRole::Admin);
    let carol = join(&store, &project, "Carol", user());
    let actor = bob.session().account().id();
    let service = UsersService::new(&store, VerifiedAccount(actor), &project);
    let host = UsersService::new(&store, VerifiedHostOwner, &project);
    let issued = service
        .create_invite(&project, user(), 10, InviteExpiry::SevenDays, now())
        .unwrap();
    let reset = host.issue_reset_link(actor, now()).unwrap();
    let before = document(&dir);
    service.set_mode(MultiUserMode::Off).unwrap();
    let mut disabled = before.clone();
    disabled["mode"] = json!("off");
    assert_eq!(document(&dir), disabled);
    for client in [&service, &host] {
        assert_actor_refused(
            client,
            &project,
            actor,
            issued.id().as_str(),
            AdministrationError::Disabled,
        );
    }
    assert_eq!(
        service.set_mode(MultiUserMode::On),
        Err(AdministrationError::Denied)
    );
    assert!(store
        .session_account(owner.token().as_str())
        .unwrap()
        .is_none());
    assert_eq!(document(&dir), disabled);
    host.set_mode(MultiUserMode::On).unwrap();
    assert_eq!(document(&dir), before);
    assert_signed_in(&store, &owner, AccountRole::Admin);
    assert_signed_in(&store, bob.session(), AccountRole::Admin);
    assert_eq!(
        store
            .pending_grant(carol.session().account().id())
            .unwrap()
            .as_ref(),
        carol.grant()
    );
    assert!(
        matches!(store.inspect_reset_link(reset.code.as_str(), now()).unwrap(), ResetLink::Usable(name) if name.as_str() == "Bob")
    );
    assert_eq!(
        service.list_invites(now()).unwrap()[0].invite.id(),
        issued.id()
    );
}

#[test]
fn malformed_state_is_not_an_empty_list_or_a_successful_mutation() {
    let (dir, store, project, _) = setup();
    let bob = join(&store, &project, "Bob", InviteRole::Admin);
    let host = UsersService::new(&store, VerifiedHostOwner, &project);
    let issued = host
        .create_invite(&project, user(), 1, InviteExpiry::Never, now())
        .unwrap();
    let path = dir.path().join(FILE);
    fs::write(&path, b"{").unwrap();
    assert_actor_refused(
        &host,
        &project,
        bob.session().account().id(),
        issued.id().as_str(),
        AdministrationError::Store(AccountStoreError::Malformed),
    );
    assert_eq!(fs::read(&path).unwrap(), b"{");
}
