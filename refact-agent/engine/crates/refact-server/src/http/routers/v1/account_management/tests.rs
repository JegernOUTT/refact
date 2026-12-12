use std::sync::Arc;
use std::time::UNIX_EPOCH;

use refact_auth_core::{AccountStore, Invite, InviteRedemption, ResetLink};
use tempfile::TempDir;
use tower::ServiceExt;

use super::*;
use crate::tasks::{storage, types::TaskOwnerId};

const PASSWORD: &str = "temporary test password";
const INVITES: &str = "/users/invites";

struct Site {
    _dir: TempDir,
    app: AppState,
    host: RequestIdentity,
    project: ProjectId,
}

impl Site {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let accounts = Arc::new(AccountStore::new(dir.path().join("multiuser.json")).unwrap());
        accounts.bootstrap_first_admin("Alice", PASSWORD).unwrap();
        let project = ProjectId::parse("atlas").unwrap();
        let host = RequestIdentity::for_test(accounts, root, project.clone(), true, None);
        Self {
            _dir: dir,
            app: AppState::from_gcx(gcx).await,
            host,
            project,
        }
    }

    fn join(&self, name: &str, role: InviteRole) -> InviteRedemption {
        let now = SystemTime::now();
        let accounts = &self.host.accounts;
        let invite = accounts
            .issue_invite(&self.project, role, 1, InviteExpiry::Never, now)
            .unwrap();
        let grants = GrantStore::new(self.host.root.as_deref().unwrap()).unwrap();
        ProjectAccess::new(accounts, &self.project, &grants)
            .accept_invite(invite.code().as_str(), name, PASSWORD, now)
            .unwrap()
    }

    fn identity(&self, user: &InviteRedemption) -> RequestIdentity {
        RequestIdentity::for_test(
            self.host.accounts.clone(),
            self.host.root.clone().unwrap(),
            self.project.clone(),
            false,
            Some(user.session().token().as_str()),
        )
    }

    async fn task(&self, name: &str, owner: Option<&str>) -> String {
        let owner = owner.map(|id| TaskOwnerId::parse(id).unwrap());
        let meta = storage::create_task_with_owner(self.app.gcx.clone(), name, owner)
            .await
            .unwrap();
        format!("task:{}", meta.id)
    }

    async fn request(
        &self,
        identity: &RequestIdentity,
        method: &str,
        path: &str,
        body: Value,
        status: StatusCode,
    ) -> Value {
        Self::request_via(
            router().with_state(self.app.clone()),
            identity,
            method,
            path,
            body,
            status,
        )
        .await
    }

    async fn request_via(
        routes: Router,
        identity: &RequestIdentity,
        method: &str,
        path: &str,
        body: Value,
        status: StatusCode,
    ) -> Value {
        let mut request = Request::builder().method(method).uri(path);
        let body = if body.is_null() {
            Body::empty()
        } else {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        };
        let mut req = request.body(body).unwrap();
        req.extensions_mut().insert(identity.clone());
        let response = routes.oneshot(req).await.unwrap();
        assert_eq!(response.status(), status, "{method} {path}");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        if status == StatusCode::NO_CONTENT || status == DENIED || status == UNAVAILABLE {
            assert!(bytes.is_empty());
        }
        if !status.is_success() || status == StatusCode::NO_CONTENT {
            return Value::Null;
        }
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn get(&self, path: &str) -> Value {
        self.request(&self.host, "GET", path, Value::Null, StatusCode::OK)
            .await
    }
}

fn member() -> InviteRole {
    InviteRole::User(InviteAccess::Selected {
        keys: BTreeSet::new(),
    })
}

#[tokio::test]
async fn invites_bind_to_project_and_current_items_and_disclose_code_only_on_issue() {
    let site = Site::new().await;
    let host = &site.host;
    let task = site.task("Release", None).await;
    let input = json!({"projectId":"atlas", "role":"user", "uses":10, "expiry":"never",
        "access":{"mode":"selected", "keys":[task]}});
    let other = ProjectId::parse("other").unwrap();
    let foreign = host
        .accounts
        .issue_invite(
            &other,
            InviteRole::Admin,
            1,
            InviteExpiry::Never,
            SystemTime::now(),
        )
        .unwrap();
    site.request(
        host,
        "DELETE",
        &format!("{INVITES}/{}", foreign.id().as_str()),
        Value::Null,
        StatusCode::NOT_FOUND,
    )
    .await;
    for (field, value, status) in [
        ("projectId", json!("other"), DENIED),
        ("role", json!("admin"), StatusCode::UNPROCESSABLE_ENTITY),
        ("uses", json!(2), StatusCode::BAD_REQUEST),
        (
            "access",
            json!({"mode":"selected", "keys":[task, task]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "access",
            json!({"mode":"selected", "keys":[task, "chat:missing"]}),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let mut bad = input.clone();
        bad[field] = value;
        site.request(host, "POST", INVITES, bad, status).await;
    }
    assert_eq!(site.get(INVITES).await, json!({"invites":[]}));
    let issued = site
        .request(host, "POST", INVITES, input, StatusCode::CREATED)
        .await;
    assert_eq!(issued.as_object().unwrap().len(), 2);
    let code = issued["code"].as_str().unwrap();
    let id = issued["id"].as_str().unwrap();
    assert!(matches!(
        host.accounts
            .inspect_invite(code, &other, SystemTime::now())
            .unwrap(),
        Invite::Unavailable
    ));
    let grants = GrantStore::new(host.root.as_deref().unwrap()).unwrap();
    let joined = ProjectAccess::new(&host.accounts, &site.project, &grants)
        .accept_invite(code, "Maya", PASSWORD, SystemTime::now())
        .unwrap();
    let account = joined.session().account().id().as_str();
    assert_eq!(
        site.get("/access/users").await,
        json!({
            "choices":[{"key":task,"title":"Release"}],
            "grants":[{"accountId": account,"grant":{"mode":"selected","keys":[task]}}]
        })
    );
    assert_eq!(
        site.get(INVITES).await,
        json!({"invites":[{
            "id":id, "role":"user", "uses":{"used":1,"limit":10}, "expiresAt":"never",
            "access":{"kind":"selected", "chats":0,"tasks":1}
        }]})
    );
    site.request(
        host,
        "DELETE",
        &format!("{INVITES}/{id}"),
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    assert!(matches!(
        host.accounts
            .inspect_invite(code, &site.project, SystemTime::now())
            .unwrap(),
        Invite::Unavailable
    ));
    assert!(matches!(
        host.accounts
            .inspect_invite(foreign.code().as_str(), &other, SystemTime::now())
            .unwrap(),
        Invite::Usable(_)
    ));
    let issued = site
        .request(
            host,
            "POST",
            INVITES,
            json!({"projectId":"atlas","role":"admin","uses":1,"expiry":"7d"}),
            StatusCode::CREATED,
        )
        .await;
    let invite = &site.get(INVITES).await["invites"][0];
    assert_eq!(invite["id"], issued["id"]);
    assert_eq!(invite["uses"], Value::Null);
    assert_eq!(invite["access"], json!({"kind":"everything"}));
    assert!(
        invite["expiresAt"].as_u64().unwrap()
            > SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
    );
}

#[tokio::test]
async fn account_actions_enforce_self_and_owner_protection_and_revalidate_sessions() {
    let site = Site::new().await;
    let host = &site.host;
    let admin = site.identity(&site.join("Admin", InviteRole::Admin));
    let user = site.join("Maya", member());
    let member = site.identity(&user);
    let uid = user.session().account().id().as_str();
    let user_path = format!("/users/{uid}");
    let actor_id = admin.account().unwrap().id().as_str();
    let accounts = site
        .request(&admin, "GET", "/users", Value::Null, StatusCode::OK)
        .await;
    let rows = accounts["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for id in [host.account().unwrap().id().as_str(), actor_id] {
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row["owner"], id != actor_id);
        assert_eq!(
            row["capabilities"],
            json!({"changeRole":false,"resetPassword":false,"remove":false,
            "signOutEverywhere":false,"manageAccess":false})
        );
        site.request(
            &admin,
            "DELETE",
            &format!("/users/{id}"),
            Value::Null,
            DENIED,
        )
        .await;
        site.request(
            &admin,
            "POST",
            &format!("/users/{id}/reset-link"),
            Value::Null,
            DENIED,
        )
        .await;
    }
    assert!(rows.contains(&json!({
        "id":uid,"username":"Maya","role":"user","owner":false,"pending":false,
        "access":{"kind":"selected","chats":0,"tasks":0},"lastActiveAt":null,
        "capabilities":{"changeRole":true,"resetPassword":true,"remove":true,
            "signOutEverywhere":true,"manageAccess":true}
    })));
    site.request(&member, "GET", "/users", Value::Null, DENIED)
        .await;
    site.request(
        &member,
        "PATCH",
        &user_path,
        json!({"role":"admin"}),
        DENIED,
    )
    .await;
    site.request(
        &admin,
        "PATCH",
        &user_path,
        json!({"role":"admin", "actor": actor_id}),
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let reset = site
        .request(
            &admin,
            "POST",
            &format!("{user_path}/reset-link"),
            Value::Null,
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(reset.as_object().unwrap().len(), 2);
    let code = reset["code"].as_str().unwrap();
    assert!(
        reset["expiresAt"].as_u64().unwrap()
            > SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
    );
    assert!(
        matches!(host.accounts.inspect_reset_link(code, SystemTime::now()).unwrap(), ResetLink::Usable(name) if name.as_str() == "Maya")
    );
    let second = host.accounts.sign_in("Maya", PASSWORD).unwrap();
    site.request(
        &admin,
        "POST",
        &format!("{user_path}/sign-out-everywhere"),
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    for session in [user.session(), &second] {
        assert!(host
            .accounts
            .session_account(session.token().as_str())
            .unwrap()
            .is_none());
    }
    site.request(
        &admin,
        "PATCH",
        &user_path,
        json!({"role":"admin"}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(
        host.accounts
            .state()
            .unwrap()
            .accounts()
            .iter()
            .find(|a| a.id().as_str() == uid)
            .unwrap()
            .role(),
        AccountRole::Admin
    );
    assert_eq!(site.get("/access/users").await["grants"], json!([]));
    site.request(
        host,
        "POST",
        &format!("/users/{actor_id}/sign-out-everywhere"),
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    site.request(&admin, "DELETE", &user_path, Value::Null, DENIED)
        .await;
    assert!(host.accounts.state().unwrap().account_id(uid).is_some());
    site.request(
        host,
        "DELETE",
        &user_path,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    assert!(host.accounts.state().unwrap().account_id(uid).is_none());
    assert!(matches!(
        host.accounts
            .inspect_reset_link(code, SystemTime::now())
            .unwrap(),
        ResetLink::Unavailable
    ));
}

fn item_path(key: &str) -> String {
    format!("/access/items/{}", key.replace(':', "%3A"))
}

#[tokio::test]
async fn item_edits_affect_one_key_and_follow_effective_access_rules() {
    let site = Site::new().await;
    let host = &site.host;
    let member = site.identity(&site.join("Maya", member()));
    let id = member.account().unwrap().id().as_str();
    let access_path = format!("/access/users/{id}");
    let owner_id = host.account().unwrap().id().as_str();
    let other = site.task("Open", Some(owner_id)).await;
    let legacy = site.task("Legacy", None).await;
    let mine = site.task("My task", Some(id)).await;
    let legacy_path = item_path(&legacy);
    let edit = format!("{legacy_path}/users/{id}");
    let replace = json!({"grant":{"mode":"selected", "keys":[other]}});
    site.request(
        host,
        "PUT",
        &access_path,
        replace.clone(),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(
        site.get("/access/users").await["grants"],
        json!([{"accountId":id, "grant":replace["grant"]}])
    );
    assert_eq!(
        site.get(&legacy_path).await,
        json!({"users":[{"id":id,"username":"Maya","granted":false,"everything":false}]})
    );
    site.request(&member, "PUT", &edit, json!({"granted":true}), DENIED)
        .await;
    site.request(
        host,
        "PUT",
        &edit,
        json!({"granted":true}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(
        site.get(&legacy_path).await,
        json!({"users":[{"id":id,"username":"Maya","granted":true,"everything":false}]})
    );
    let users = site.get("/users").await;
    let row = users["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    assert_eq!(
        row["access"],
        json!({"kind":"selected","chats":0,"tasks":2})
    );
    site.request(
        host,
        "PUT",
        &edit,
        json!({"granted":false}),
        StatusCode::NO_CONTENT,
    )
    .await;
    site.request(
        host,
        "PUT",
        &access_path,
        json!({"grant":{"mode":"selected", "keys":[legacy,"chat:missing"]}}),
        StatusCode::NOT_FOUND,
    )
    .await;
    site.request(
        host,
        "PUT",
        &access_path,
        json!({"grant":{"mode":"selected", "keys":[legacy,legacy]}}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    site.request(
        host,
        "PUT",
        &format!("/access/users/{owner_id}"),
        replace.clone(),
        DENIED,
    )
    .await;
    site.request(
        host,
        "GET",
        "/access/items/chat%3Amissing",
        Value::Null,
        StatusCode::NOT_FOUND,
    )
    .await;
    site.request(
        host,
        "PUT",
        &format!("/access/items/task%3Amissing/users/{id}"),
        json!({"granted":true}),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(site.get(&item_path(&mine)).await, json!({"users":[]}));
    site.request(
        host,
        "PUT",
        &format!("{}/users/{id}", item_path(&mine)),
        json!({"granted":false}),
        DENIED,
    )
    .await;
    assert_eq!(
        site.get("/access/users").await["grants"],
        json!([{"accountId":id, "grant":replace["grant"]}])
    );
    site.request(
        host,
        "PUT",
        &access_path,
        json!({"grant":{"mode":"everything"}}),
        StatusCode::NO_CONTENT,
    )
    .await;
    site.request(
        host,
        "PUT",
        &edit,
        json!({"granted":true}),
        StatusCode::CONFLICT,
    )
    .await;
    for (key, expected) in [(&legacy, false), (&other, true)] {
        assert_eq!(
            site.get(&item_path(key)).await,
            json!({"users":[{"id":id,"username":"Maya","granted":expected,"everything":true}]})
        );
    }
}

#[tokio::test]
async fn missing_project_unreadable_grants_and_disabled_mode_fail_closed() {
    let site = Site::new().await;
    let host = &site.host;
    let mut unscoped = host.clone();
    unscoped.project = None;
    site.request(&unscoped, "GET", INVITES, Value::Null, UNAVAILABLE)
        .await;
    let folder = host.root.as_ref().unwrap().join(".refact");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("access.json"), b"{").unwrap();
    site.request(host, "GET", "/access/users", Value::Null, UNAVAILABLE)
        .await;
    host.accounts
        .set_mode(host.actor().unwrap(), refact_auth_core::MultiUserMode::Off)
        .unwrap();
    site.request(host, "GET", INVITES, Value::Null, DENIED)
        .await;
    let off = RequestIdentity::for_test(
        host.accounts.clone(),
        host.root.clone().unwrap(),
        site.project.clone(),
        true,
        None,
    );
    site.request(&off, "GET", INVITES, Value::Null, StatusCode::NOT_FOUND)
        .await;
}

#[tokio::test]
async fn daemon_root_manages_accounts_without_project_grants_or_invites() {
    let site = Site::new().await;
    let mut host = site.host.clone();
    host.project = None;
    host.root = None;
    let member = site.identity(&site.join("Maya", member()));
    let id = member.account().unwrap().id().as_str();
    let account_path = format!("/users/{id}");
    let account = Site::request_via(
        account_router(),
        &host,
        "GET",
        "/users",
        Value::Null,
        StatusCode::OK,
    )
    .await;
    let rows = account["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row.get("access"), Some(&Value::Null));
        assert_eq!(row["capabilities"]["manageAccess"], false);
        assert_eq!(row["capabilities"]["resetPassword"], row["id"] == id);
    }
    for (method, uri, expected) in [
        ("POST", INVITES, StatusCode::METHOD_NOT_ALLOWED),
        ("GET", "/access/users", StatusCode::NOT_FOUND),
        (
            "PUT",
            "/access/items/task%3Afoo/users/123",
            StatusCode::NOT_FOUND,
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .extension(host.clone())
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            account_router().oneshot(request).await.unwrap().status(),
            expected
        );
    }
    Site::request_via(
        account_router(),
        &member,
        "DELETE",
        &account_path,
        Value::Null,
        DENIED,
    )
    .await;
    site.request(&host, "DELETE", &account_path, Value::Null, UNAVAILABLE)
        .await;
    Site::request_via(
        account_router(),
        &host,
        "PATCH",
        &account_path,
        json!({"role":"admin"}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert!(!member.revalidate().await);
    Site::request_via(
        account_router(),
        &host,
        "DELETE",
        &account_path,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    assert!(host.accounts.state().unwrap().account_id(id).is_none());
}

#[tokio::test]
async fn deleted_items_are_not_resubmitted_by_the_access_sheet() {
    let site = Site::new().await;
    let host = &site.host;
    let user = site.join("Maya", member());
    let id = user.session().account().id().as_str();
    let target = format!("/access/users/{id}");
    let old = site.task("Soon gone", None).await;
    let kept = site.task("Keep", None).await;
    site.request(
        host,
        "PUT",
        &target,
        json!({"grant":{"mode":"selected","keys":[old, kept]}}),
        StatusCode::NO_CONTENT,
    )
    .await;
    storage::delete_task(site.app.gcx.clone(), old.strip_prefix("task:").unwrap())
        .await
        .unwrap();
    let access = site.get("/access/users").await;
    let current = &access["grants"][0]["grant"];
    assert_eq!(*current, json!({"mode":"selected","keys":[kept]}));
    let users = site.get("/users").await;
    let row = users["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    assert_eq!(
        row["access"],
        json!({"kind":"selected","chats":0,"tasks":1})
    );
    let store = GrantStore::new(host.root.as_deref().unwrap()).unwrap();
    let account = caller::AccountId::new(id).unwrap();
    let before = store.grant(&account).unwrap().unwrap();
    assert_eq!(
        before,
        Grant::Selected {
            keys: BTreeSet::from([old.parse().unwrap(), kept.parse().unwrap()])
        }
    );
    site.request(
        host,
        "PUT",
        &target,
        json!({"grant":current}),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(
        store.grant(&account).unwrap().unwrap(),
        Grant::Selected {
            keys: BTreeSet::from([kept.parse().unwrap()])
        }
    );
}

#[tokio::test]
async fn unfinished_grant_is_removable_but_not_an_active_access_target() {
    let site = Site::new().await;
    let host = &site.host;
    let now = SystemTime::now();
    let issued = host
        .accounts
        .issue_invite(&site.project, member(), 1, InviteExpiry::Never, now)
        .unwrap();
    let pending = host
        .accounts
        .redeem_invite(issued.code().as_str(), &site.project, "Dana", PASSWORD, now)
        .unwrap();
    let id = pending.session().account().id();
    assert!(host.accounts.pending_grant(id).unwrap().is_some());
    let account_path = format!("/users/{}", id.as_str());
    let accounts = site.get("/users").await;
    let row = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id.as_str())
        .unwrap();
    assert_eq!(row["pending"], true);
    assert_eq!(row.get("access"), Some(&Value::Null));
    assert_eq!(
        row["capabilities"],
        json!({
            "changeRole":false,"resetPassword":false,"remove":true,
            "signOutEverywhere":false,"manageAccess":false
        })
    );
    assert_eq!(site.get("/access/users").await["grants"], json!([]));
    site.request(
        host,
        "POST",
        &format!("{account_path}/sign-out-everywhere"),
        Value::Null,
        StatusCode::CONFLICT,
    )
    .await;
    site.request(
        host,
        "PUT",
        &format!("/access/users/{}", id.as_str()),
        json!({"grant":{"mode":"everything"}}),
        DENIED,
    )
    .await;
    site.request(
        host,
        "DELETE",
        &account_path,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    assert!(host.accounts.pending_grant(id).unwrap().is_none());
    assert!(host
        .accounts
        .state()
        .unwrap()
        .account_id(id.as_str())
        .is_none());
}
