use std::fs;
use std::sync::Barrier;
use std::time::{Duration, UNIX_EPOCH};

use refact_auth_core::{
    AccountStoreError,
    AdministrationActor::{VerifiedAccount, VerifiedHostOwner},
    Invite, InviteExpiry, InviteRole, IssuedInvite, MultiUserMode, SignInError,
};
use refact_runtime_api::caller::{Account, AccountRole as RuntimeRole, Caller};
use refact_runtime_api::resource_access::{resource_access, Access, CreatedBy, Resource};
use tempfile::TempDir;

use super::*;

const PASSWORD: &str = "temporary fixture passphrase";

fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

fn keys(values: &[&str]) -> BTreeSet<ResourceKey> {
    values.iter().map(|key| key.parse().unwrap()).collect()
}

fn selected(values: &[&str]) -> Grant {
    Grant::Selected {
        keys: keys(values),
    }
}

fn user(values: &[&str]) -> InviteRole {
    InviteRole::User(InviteAccess::Selected {
        keys: values.iter().map(|key| key.to_string()).collect(),
    })
}

struct Fixture {
    auth: TempDir,
    root: TempDir,
    accounts: AccountStore,
    grants: GrantStore,
    project: ProjectId,
    owner: AccountId,
}

impl Fixture {
    fn new() -> Self {
        let auth = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let accounts = AccountStore::new(auth.path().join("multiuser.json")).unwrap();
        let owner = accounts
            .bootstrap_first_admin("Alice", PASSWORD)
            .unwrap()
            .id()
            .clone();
        let grants = GrantStore::new(root.path()).unwrap();
        Self {
            auth,
            root,
            accounts,
            grants,
            project: ProjectId::parse("Atlas").unwrap(),
            owner,
        }
    }

    fn reopen(&self) -> AccountStore {
        AccountStore::new(self.auth.path().join("multiuser.json")).unwrap()
    }

    fn access(&self) -> ProjectAccess<'_> {
        ProjectAccess::new(&self.accounts, &self.project, &self.grants)
    }

    fn named<'a>(
        &'a self,
        actor: AdministrationActor<'a>,
        keys: &'a BTreeSet<ResourceKey>,
    ) -> NamedAccess<'a> {
        self.access()
            .named(
                actor,
                ProjectResources {
                    project: &self.project,
                    keys,
                },
            )
            .unwrap()
    }

    fn issue(&self, role: InviteRole) -> IssuedInvite {
        self.accounts
            .issue_invite(&self.project, role, 1, InviteExpiry::OneDay, now())
            .unwrap()
    }

    fn redeem(&self, name: &str, role: InviteRole) -> InviteRedemption {
        let invite = self.issue(role);
        self.accounts
            .redeem_invite(invite.code().as_str(), &self.project, name, PASSWORD, now())
            .unwrap()
    }

    fn finish(&self, redemption: InviteRedemption) -> Result<InviteRedemption, ProjectAccessError> {
        self.access()
            .finish_redemption(&self.grants.project()?, redemption)
    }

    fn join(&self, name: &str, role: InviteRole) -> AccountId {
        let invite = self.issue(role);
        self.access()
            .accept_invite(invite.code().as_str(), name, PASSWORD, now())
            .unwrap()
            .session()
            .account()
            .id()
            .clone()
    }

    fn grant(&self, account: &AccountId) -> Option<Grant> {
        GrantStore::new(self.root.path())
            .unwrap()
            .grant(&RuntimeAccountId::new(account.as_str()).unwrap())
            .unwrap()
    }
}

#[test]
fn redemption_publishes_exact_grants_and_only_returns_live_sessions() {
    let f = Fixture::new();
    let other = RuntimeAccountId::new("other").unwrap();
    f.grants
        .replace(&other, Some(selected(&["task:keep"])))
        .unwrap();
    let cases = [
        (
            "Bob",
            user(&["chat:root:x", "task:root", "chat:root"]),
            Some(selected(&["chat:root:x", "chat:root", "task:root"])),
        ),
        (
            "Carol",
            InviteRole::User(InviteAccess::Everything {}),
            Some(Grant::Everything {}),
        ),
        (
            "Faye",
            InviteRole::User(InviteAccess::AllProject {}),
            Some(Grant::AllProject {}),
        ),
        ("Dan", user(&[]), Some(selected(&[]))),
        ("Erin", InviteRole::Admin, None),
    ];
    for (name, role, grant) in cases {
        let invite = f.issue(role);
        let code = invite.code().as_str();
        let result = f
            .access()
            .accept_invite(code, name, PASSWORD, now())
            .unwrap();
        let token = result.session().token().as_str();
        let account = result.session().account();
        if let Some(pending) = result.grant() {
            assert_eq!(pending.account(), account.id());
            assert_eq!(pending.project(), &f.project);
        }
        assert_eq!(result.grant().is_some(), grant.is_some());
        let reopened = f.reopen();
        let active = reopened.session_account(token).unwrap().unwrap();
        assert_eq!(active.id(), account.id());
        assert_eq!(active.username().as_str(), name);
        assert_eq!(
            active.role(),
            if grant.is_some() {
                AccountRole::User
            } else {
                AccountRole::Admin
            }
        );
        assert_eq!(reopened.pending_grant(account.id()).unwrap(), None);
        assert_eq!(f.grant(account.id()), grant);
        assert_eq!(
            reopened.sign_in(name, PASSWORD).unwrap().account().id(),
            account.id()
        );
        assert!(matches!(
            reopened.inspect_invite(code, &f.project, now()).unwrap(),
            Invite::Unavailable
        ));
        assert_eq!(
            f.grants.grant(&other).unwrap(),
            Some(selected(&["task:keep"]))
        );
        for text in [
            fs::read_to_string(f.auth.path().join("multiuser.json")).unwrap(),
            fs::read_to_string(f.root.path().join(".refact/access.json")).unwrap(),
            format!("{result:?}"),
        ] {
            assert!(!text.contains(code) && !text.contains(token) && !text.contains(PASSWORD));
        }
    }
}

#[test]
fn other_or_missing_project_cannot_consume_an_invite() {
    let f = Fixture::new();
    let invite = f.issue(user(&["task:x"]));
    let code = invite.code().as_str();
    let other = ProjectId::parse("atlas").unwrap();
    assert_eq!(
        ProjectAccess::new(&f.accounts, &other, &f.grants)
            .accept_invite(code, "Bob", PASSWORD, now())
            .unwrap_err(),
        ProjectAccessError::Invite(InviteError::Unavailable)
    );
    let absent = f.root.path().join("removed");
    let grants = GrantStore::new(&absent).unwrap();
    let access = ProjectAccess::new(&f.accounts, &f.project, &grants);
    assert!(matches!(
        access.accept_invite(code, "Bob", PASSWORD, now()),
        Err(ProjectAccessError::Grants(GrantStoreError::Folder(_)))
    ));
    assert!(!absent.exists());
    assert!(!f.root.path().join(".refact").exists());
    assert_eq!(f.reopen().state().unwrap().accounts().len(), 1);
    assert!(matches!(
        f.reopen().inspect_invite(code, &f.project, now()).unwrap(),
        Invite::Usable(_)
    ));
}

#[test]
fn an_intent_for_a_different_project_cannot_be_completed_here() {
    let f = Fixture::new();
    let redemption = f.redeem("Bob", user(&["task:one"]));
    let account = redemption.session().account().id().clone();
    let token = redemption.session().token().as_str().to_owned();
    let pending = redemption.grant().unwrap().clone();
    let other = ProjectId::parse("atlas").unwrap();
    let service = ProjectAccess::new(&f.accounts, &other, &f.grants);
    assert_eq!(
        service
            .finish_redemption(&f.grants.project().unwrap(), redemption)
            .unwrap_err(),
        ProjectAccessError::PendingGrantMismatch
    );
    assert!(!f.root.path().join(".refact").exists());
    let accounts = f.reopen();
    assert_eq!(accounts.pending_grant(&account).unwrap(), Some(pending));
    assert!(accounts.session_account(&token).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn remounted_project_during_redemption_does_not_activate_a_user_in_the_new_root() {
    let f = Fixture::new();
    let original = f.grants.project().unwrap();
    let redemption = f.redeem("Bob", user(&["task:one"]));
    let pending = redemption.grant().unwrap().clone();
    let token = redemption.session().token().as_str().to_owned();
    let saved = f.auth.path().join("original-project");
    fs::rename(f.root.path(), &saved).unwrap();
    fs::create_dir(f.root.path()).unwrap();
    assert_eq!(
        f.access()
            .finish_redemption(&original, redemption)
            .unwrap_err(),
        ProjectAccessError::PendingGrantMismatch
    );
    assert!(!f.root.path().join(".refact").exists());
    let reopened = f.reopen();
    assert_eq!(
        reopened.pending_grant(pending.account()).unwrap().as_ref(),
        Some(&pending)
    );
    assert!(reopened.session_account(&token).unwrap().is_none());
}

#[test]
fn failed_grant_writes_retain_the_exact_intent_and_deny_sign_in() {
    for corrupt in [true, false] {
        let f = Fixture::new();
        let folder = f.root.path().join(".refact");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("access.json");
        if corrupt {
            fs::write(&file, b"[1,{}]").unwrap();
        } else {
            fs::create_dir(folder.join("access.json.lock")).unwrap();
        }
        let access = InviteAccess::Selected {
            keys: BTreeSet::from(["task:one".to_owned()]),
        };
        let invite = f.issue(InviteRole::User(access.clone()));
        let code = invite.code().as_str();
        let err = f
            .access()
            .accept_invite(code, "Bob", PASSWORD, now())
            .unwrap_err();
        if corrupt {
            assert_eq!(err, ProjectAccessError::Grants(GrantStoreError::Corrupt));
            assert_eq!(fs::read(file).unwrap(), b"[1,{}]");
        } else {
            assert!(matches!(
                err,
                ProjectAccessError::Grants(GrantStoreError::Locking(_))
            ));
            assert!(!file.exists());
        }
        let reopened = f.reopen();
        let state = reopened.state().unwrap();
        let bob = state
            .accounts()
            .iter()
            .find(|item| item.username().as_str() == "Bob")
            .unwrap();
        let intent = reopened.pending_grant(bob.id()).unwrap().unwrap();
        assert_eq!(intent.account(), bob.id());
        assert_eq!(intent.project(), &f.project);
        assert_eq!(intent.access(), &access);
        assert_eq!(
            reopened.sign_in("Bob", PASSWORD).unwrap_err(),
            SignInError::Denied
        );
        assert!(matches!(
            reopened.inspect_invite(code, &f.project, now()).unwrap(),
            Invite::Unavailable
        ));
        assert!(!format!("{err:?} {err}").contains(code));
    }
}

#[test]
fn a_failed_completion_keeps_published_access_provisional() {
    let f = Fixture::new();
    let redemption = f.redeem("Bob", user(&["chat:x"]));
    let pending = redemption.grant().unwrap().clone();
    let token = redemption.session().token().as_str().to_owned();
    assert!(f.reopen().session_account(&token).unwrap().is_none());
    let lock = f.auth.path().join("multiuser.json.lock");
    fs::rename(&lock, f.auth.path().join("original-lock")).unwrap();
    fs::create_dir(lock).unwrap();
    assert!(matches!(
        f.finish(redemption),
        Err(ProjectAccessError::Invite(InviteError::Store(
            AccountStoreError::Storage(_)
        )))
    ));
    assert_eq!(f.grant(pending.account()), Some(selected(&["chat:x"])));
    let reopened = f.reopen();
    assert_eq!(
        reopened.pending_grant(pending.account()).unwrap().as_ref(),
        Some(&pending)
    );
    assert!(reopened.session_account(&token).unwrap().is_none());
    assert_eq!(
        reopened.sign_in("Bob", PASSWORD).unwrap_err(),
        SignInError::Denied
    );
}

#[test]
fn stale_intent_removed_user_and_revoked_admin_never_return_sessions() {
    let f = Fixture::new();
    let stale = f.redeem("Bob", user(&["chat:x"]));
    let bob = stale.session().account().id().clone();
    let path = f.auth.path().join("multiuser.json");
    let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    file["pending_grants"][0]["access"] = serde_json::json!({"mode":"everything"});
    fs::write(path, serde_json::to_vec(&file).unwrap()).unwrap();
    assert_eq!(
        f.finish(stale).unwrap_err(),
        ProjectAccessError::PendingGrantMismatch
    );
    assert_eq!(f.grant(&bob), None);
    assert_eq!(
        f.reopen().pending_grant(&bob).unwrap().unwrap().access(),
        &InviteAccess::Everything {}
    );
    let removed = f.redeem("Carol", user(&["task:y"]));
    let carol = removed.session().account().id().clone();
    f.accounts
        .remove_account(VerifiedHostOwner, &carol)
        .unwrap();
    assert_eq!(
        f.finish(removed).unwrap_err(),
        ProjectAccessError::PendingGrantMismatch
    );
    assert_eq!(f.grant(&carol), None);
    let admin = f.redeem("Dan", InviteRole::Admin);
    assert_eq!(
        f.accounts
            .revoke_account_sessions(admin.session().account().id())
            .unwrap(),
        1
    );
    assert_eq!(
        f.finish(admin).unwrap_err(),
        ProjectAccessError::InactiveSession
    );
}

#[test]
fn invalid_invite_keys_fail_as_a_whole_without_partial_selection() {
    for bad in ["task:", "Chat:x", "chat:two words", "other:unknown"] {
        let access = InviteAccess::Selected {
            keys: BTreeSet::from(["chat:ok".to_owned(), bad.to_owned()]),
        };
        assert_eq!(starting_grant(&access), Err(InviteError::InvalidAccess));
    }
}

#[test]
fn snapshots_only_include_eligible_accounts_and_mutations_recheck_authority() {
    let f = Fixture::new();
    let admin = f.join("Admin", InviteRole::Admin);
    let bob = f.join("Bob", user(&["chat:old"]));
    let carol = f.join("Carol", user(&[]));
    f.grants
        .replace(&runtime_id(&carol).unwrap(), None)
        .unwrap();
    let pending = f.redeem("Dan", user(&[]));
    let dan = pending.session().account().id();
    let inventory = keys(&["task:ok"]);
    let named = f.named(VerifiedAccount(&admin), &inventory);
    let host = f.named(VerifiedHostOwner, &inventory);
    let snapshot = named.snapshot().unwrap();
    assert_eq!(snapshot.len(), 2);
    assert!(snapshot.contains(&NamedGrant {
        account: bob.clone(),
        grant: selected(&["chat:old"])
    }));
    assert!(snapshot.contains(&NamedGrant {
        account: carol.clone(),
        grant: selected(&[])
    }));
    assert_eq!(host.snapshot().unwrap(), snapshot);
    let denied = ProjectAccessError::Administration(AdministrationError::Denied);
    let key = "task:ok".parse().unwrap();
    for target in [&admin, &f.owner, dan] {
        assert_eq!(named.replace(target, Grant::Everything {}), Err(denied));
        assert_eq!(named.set_item(target, &key, true), Err(denied));
        assert_eq!(f.grant(target), None);
    }
    for actor in [&bob, dan] {
        let ordinary = f.named(VerifiedAccount(actor), &inventory);
        assert_eq!(ordinary.snapshot(), Err(denied));
        assert_eq!(ordinary.replace(&carol, Grant::Everything {}), Err(denied));
        assert_eq!(ordinary.set_item(&carol, &key, true), Err(denied));
    }
    assert_eq!(f.grant(&carol), None);
    assert!(!named.set_item(&carol, &key, false).unwrap().changed);
    assert_eq!(f.grant(&carol), None);
    assert!(named.set_item(&carol, &key, true).unwrap().changed);
    assert_eq!(f.grant(&carol), Some(selected(&["task:ok"])));
    f.accounts
        .change_role(VerifiedHostOwner, &admin, AccountRole::User)
        .unwrap();
    assert_eq!(named.snapshot(), Err(denied));
    assert_eq!(named.set_item(&carol, &key, false), Err(denied));
    assert_eq!(f.grant(&carol), Some(selected(&["task:ok"])));
    f.accounts
        .remove_account(VerifiedHostOwner, &carol)
        .unwrap();
    assert_eq!(
        host.replace(&carol, selected(&[])),
        Err(ProjectAccessError::Administration(
            AdministrationError::UnknownAccount
        ))
    );
    assert_eq!(f.grant(&carol), Some(selected(&["task:ok"])));
    f.accounts
        .set_mode(VerifiedHostOwner, MultiUserMode::Off)
        .unwrap();
    let disabled = ProjectAccessError::Administration(AdministrationError::Disabled);
    assert_eq!(host.snapshot(), Err(disabled));
    assert_eq!(host.set_item(&bob, &key, true), Err(disabled));
    assert_eq!(f.grant(&bob), Some(selected(&["chat:old"])));
}

#[test]
fn replacement_and_item_changes_are_scoped_and_preserve_unrelated_grants() {
    let f = Fixture::new();
    let bob = f.join("Bob", user(&["chat:old"]));
    let carol = f.join("Carol", user(&["task:keep"]));
    let inventory = keys(&["chat:one", "task:two"]);
    let other_project = ProjectId::parse("Other").unwrap();
    assert!(matches!(
        f.access().named(
            VerifiedHostOwner,
            ProjectResources {
                project: &other_project,
                keys: &inventory
            }
        ),
        Err(ProjectAccessError::Administration(
            AdministrationError::ProjectMismatch
        ))
    ));
    let other_root = TempDir::new().unwrap();
    let other = GrantStore::new(other_root.path()).unwrap();
    let id = runtime_id(&bob).unwrap();
    other.replace(&id, Some(Grant::Everything {})).unwrap();
    let service = f.named(VerifiedAccount(&f.owner), &inventory);
    let unknown = ProjectAccessError::UnknownResource;
    assert_eq!(
        service.replace(&bob, selected(&["chat:one", "task:one"])),
        Err(unknown)
    );
    for shared in [true, false] {
        assert_eq!(
            service.set_item(&bob, &"task:one".parse().unwrap(), shared),
            Err(unknown)
        );
    }
    assert_eq!(f.grant(&bob), Some(selected(&["chat:old"])));
    let chat = "chat:one".parse().unwrap();
    assert_eq!(
        service.set_item(&bob, &chat, true).unwrap(),
        GrantChange {
            project: f.project.clone(),
            account: bob.clone(),
            changed: true
        }
    );
    assert!(!service.set_item(&bob, &chat, true).unwrap().changed);
    assert_eq!(f.grant(&bob), Some(selected(&["chat:one", "chat:old"])));
    assert!(service.set_item(&bob, &chat, false).unwrap().changed);
    assert_eq!(f.grant(&bob), Some(selected(&["chat:old"])));
    let host = f.named(VerifiedHostOwner, &inventory);
    assert!(host.replace(&bob, selected(&["task:two"])).unwrap().changed);
    assert_eq!(f.grant(&bob), Some(selected(&["task:two"])));
    assert!(!host.replace(&bob, selected(&["task:two"])).unwrap().changed);
    assert_eq!(f.grant(&carol), Some(selected(&["task:keep"])));
    assert_eq!(other.grant(&id).unwrap(), Some(Grant::Everything {}));
}

#[test]
fn explicit_access_preserves_ownership_and_does_not_expand_everything_to_legacy_keys() {
    let f = Fixture::new();
    let bob = f.join("Bob", InviteRole::User(InviteAccess::Everything {}));
    let caller = Caller::Account(Account {
        id: runtime_id(&bob).unwrap(),
        role: RuntimeRole::User,
    });
    let inventory = keys(&["chat:mine", "task:legacy", "chat:other"]);
    let named = f.named(VerifiedHostOwner, &inventory);
    let mine = Resource {
        key: "chat:mine".parse().unwrap(),
        created_by: CreatedBy::Account(runtime_id(&bob).unwrap()),
    };
    let legacy = Resource {
        key: "task:legacy".parse().unwrap(),
        created_by: CreatedBy::Unknown,
    };
    let other = Resource {
        key: "chat:other".parse().unwrap(),
        created_by: CreatedBy::Account(runtime_id(&f.owner).unwrap()),
    };
    let effective =
        |resource: &Resource| resource_access(&caller, resource, f.grant(&bob).as_ref());
    assert_eq!(effective(&other), Access::Allow);
    assert_eq!(effective(&legacy), Access::Deny);
    for shared in [false, true] {
        assert_eq!(
            named.set_item(&bob, &legacy.key, shared),
            Err(ProjectAccessError::RequiresReplacement)
        );
    }
    assert_eq!(f.grant(&bob), Some(Grant::Everything {}));
    named.replace(&bob, selected(&["chat:mine"])).unwrap();
    assert_eq!(effective(&other), Access::Deny);
    named.set_item(&bob, &mine.key, false).unwrap();
    assert_eq!(f.grant(&bob), Some(selected(&[])));
    assert_eq!(effective(&mine), Access::Allow);
    named.set_item(&bob, &legacy.key, true).unwrap();
    assert_eq!(effective(&legacy), Access::Allow);
    named.set_item(&bob, &legacy.key, false).unwrap();
    assert_eq!(effective(&legacy), Access::Deny);
}

#[test]
fn concurrent_item_edits_on_one_account_all_survive() {
    let f = Fixture::new();
    let bob = f.join("Bob", user(&["task:old", "chat:keep"]));
    let inventory = keys(&["task:old", "chat:a", "chat:b", "task:c", "task:d", "task:e"]);
    let start = Barrier::new(inventory.len());
    std::thread::scope(|scope| {
        for key in &inventory {
            let (f, bob, inventory, start) = (&f, &bob, &inventory, &start);
            scope.spawn(move || {
                start.wait();
                let accounts = f.reopen();
                let grants = GrantStore::new(f.root.path()).unwrap();
                let service = ProjectAccess::new(&accounts, &f.project, &grants)
                    .named(
                        VerifiedHostOwner,
                        ProjectResources {
                            project: &f.project,
                            keys: inventory,
                        },
                    )
                    .unwrap();
                assert!(
                    service
                        .set_item(bob, key, key.id().as_str() != "old")
                        .unwrap()
                        .changed
                );
            });
        }
    });
    assert_eq!(
        f.grant(&bob),
        Some(selected(&[
            "chat:keep",
            "chat:a",
            "chat:b",
            "task:c",
            "task:d",
            "task:e"
        ]))
    );
}

#[test]
fn unreadable_accounts_or_grants_never_become_empty_snapshots_or_successful_edits() {
    let f = Fixture::new();
    let inventory = keys(&["chat:a"]);
    let named = f.named(VerifiedHostOwner, &inventory);
    assert!(named.snapshot().unwrap().is_empty());
    let folder = f.root.path().join(".refact");
    fs::create_dir(&folder).unwrap();
    let path = folder.join("access.json");
    fs::write(&path, b"{").unwrap();
    let corrupt = ProjectAccessError::Grants(GrantStoreError::Corrupt);
    assert_eq!(named.snapshot(), Err(corrupt));
    fs::remove_file(&path).unwrap();
    let bob = f.join("Bob", user(&["chat:a"]));
    let real = fs::read(&path).unwrap();
    fs::write(&path, b"{").unwrap();
    assert_eq!(named.replace(&bob, selected(&[])), Err(corrupt));
    assert_eq!(fs::read(&path).unwrap(), b"{");
    fs::write(&path, &real).unwrap();
    fs::write(f.auth.path().join("multiuser.json"), b"{").unwrap();
    let account_error = ProjectAccessError::Administration(AdministrationError::Store(
        AccountStoreError::Malformed,
    ));
    assert_eq!(named.snapshot(), Err(account_error));
    assert_eq!(
        named.set_item(&bob, &"chat:a".parse().unwrap(), false),
        Err(account_error)
    );
    assert_eq!(fs::read(&path).unwrap(), real);
}
