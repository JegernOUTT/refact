use std::{fs, sync::Arc};

use hyper::body::to_bytes;
use refact_auth_core::{
    AccountStore, AdministrationActor, InviteAccess, InviteExpiry, InviteRole,
    MultiUserMode as StoreMode,
};
use refact_lsp::host::auth_tokens::browser_form::SIGN_IN_FORM_MAX_BYTES;
use refact_runtime_api::caller::AccountId;
use refact_runtime_api::resource_access::Grant;
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

use super::*;

const LOGIN: &str = "username=Ada&password=exact%2Bvalue+123";
const PASSWORD: &str = "exact+value 123";
const JOIN: &str = "username=Bob&password=another+password";

struct Fixture {
    temp: TempDir,
    accounts: Arc<AccountStore>,
    project: ProjectId,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let accounts = AccountStore::new(temp.path().join("multiuser.json")).unwrap();
        Self {
            temp,
            accounts: Arc::new(accounts),
            project: ProjectId::parse("demo").unwrap(),
        }
    }

    fn bootstrap(&self) -> NewSession {
        self.accounts
            .bootstrap_first_admin_session("Ada", PASSWORD)
            .unwrap()
    }

    fn identity(&self, owner: bool, session: Option<&str>) -> RequestIdentity {
        RequestIdentity::for_test(
            self.accounts.clone(),
            self.temp.path().to_owned(),
            self.project.clone(),
            owner,
            session,
        )
    }

    fn project_browser(&self) -> RequestIdentity {
        let mut identity = self.identity(false, None);
        identity.mount = "/p/demo/".into();
        identity
    }

    fn issue_invite(&self, role: InviteRole) -> String {
        let invite = self
            .accounts
            .issue_invite(
                &self.project,
                role,
                1,
                InviteExpiry::Never,
                SystemTime::now(),
            )
            .unwrap();
        format!("invite/{}", invite.code().as_str())
    }

    fn stored(&self) -> Vec<u8> {
        fs::read(self.temp.path().join("multiuser.json")).unwrap()
    }
}

struct ResultPage {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl ResultPage {
    fn json(&self) -> Value {
        assert_eq!(self.status, StatusCode::OK);
        assert_eq!(self.headers[header::CONTENT_TYPE], "application/json");
        serde_json::from_str(&self.body).unwrap()
    }

    fn refused(&self, status: StatusCode) {
        assert_eq!(self.status, status);
        assert!(!self.headers.contains_key(header::LOCATION));
        assert!(!self.headers.contains_key(header::SET_COOKIE));
    }

    fn redirect(&self, location: &str) {
        assert_eq!(self.status, StatusCode::SEE_OTHER);
        assert_eq!(self.headers[header::LOCATION], location);
        assert!(self.body.is_empty());
    }

    fn session(&self, location: &str) -> &str {
        self.redirect(location);
        let cookie = &self.headers[header::SET_COOKIE];
        assert!(cookie.is_sensitive());
        let (value, attributes) = cookie.to_str().unwrap().split_once(';').unwrap();
        assert_eq!(
            attributes,
            " Path=/; HttpOnly; SameSite=Strict; Max-Age=315360000"
        );
        value.strip_prefix("refact_session=").unwrap()
    }
}

fn post_form(body: &str) -> Request<Body> {
    Request::post("/")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn with_cookie(mut request: Request<Body>, token: &str) -> Request<Body> {
    request.headers_mut().insert(
        header::COOKIE,
        format!("theme=dark; refact_session={token}")
            .parse()
            .unwrap(),
    );
    request
}

async fn send(identity: RequestIdentity, path: &str, mut request: Request<Body>) -> ResultPage {
    let prefix = if identity.mount == "/" {
        "/v1"
    } else {
        "/p/:project_id/v1"
    };
    *request.uri_mut() = format!("{}v1/auth/{path}", identity.mount).parse().unwrap();
    request.extensions_mut().insert(identity);
    let response = Router::new()
        .nest(prefix, router())
        .oneshot(request)
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    assert_eq!(parts.headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(parts.headers["referrer-policy"], "no-referrer");
    ResultPage {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8(to_bytes(body).await.unwrap().to_vec()).unwrap(),
    }
}

async fn get_info(identity: RequestIdentity, path: &str) -> Value {
    send(identity, path, Request::new(Body::empty()))
        .await
        .json()
}

#[tokio::test]
async fn native_setup_creates_a_missing_account_directory_only_when_eligible() {
    let mut fixture = Fixture::new();
    let config = fixture.temp.path().join("nested/daemon");
    fixture.accounts = Arc::new(AccountStore::new(config.join("multiuser.json")).unwrap());
    let browser = fixture.identity(false, None);
    assert_eq!(
        get_info(browser.clone(), "whoami").await["setupAllowed"],
        true
    );
    let mut unavailable = browser.clone();
    unavailable.setup_allowed = false;
    send(unavailable, "enable", post_form(LOGIN))
        .await
        .refused(StatusCode::FORBIDDEN);
    assert!(!config.exists());

    let page = send(browser, "enable", post_form(LOGIN)).await;
    let token = page.session("/");
    let reopened = AccountStore::new(config.join("multiuser.json")).unwrap();
    let (state, account) = reopened.state_with_session(Some(token)).unwrap();
    assert_eq!(state.mode(), StoreMode::On);
    assert_eq!(state.owner(), Some(account.unwrap().id()));
}

#[tokio::test]
async fn setup_reports_the_invalid_field_and_cannot_replace_existing_admin() {
    let fixture = Fixture::new();
    let owner = fixture.identity(true, None);
    assert_eq!(
        get_info(owner.clone(), "whoami").await,
        json!({
            "mode":"off", "caller":{"kind":"owner", "account":null},
            "projectId":"demo", "setupAllowed":true, "workspaceSyncAllowed":true,
        })
    );
    for (form, message) in [
        (
            "username=owner&password=12345678",
            "This username is reserved. Choose a different one.",
        ),
        ("username=Ada&password=", "Enter a password."),
    ] {
        let rejected = send(owner.clone(), "enable", post_form(form)).await;
        rejected.refused(StatusCode::BAD_REQUEST);
        assert_eq!(rejected.body, message);
    }
    assert!(!fixture.temp.path().join("multiuser.json").exists());

    let page = send(owner.clone(), "enable", post_form(LOGIN)).await;
    let token = page.session("/");
    let linked = fixture.accounts.session_account(token).unwrap().unwrap();
    assert_eq!(fixture.accounts.state().unwrap().owner(), Some(linked.id()));
    let before = fixture.stored();
    send(owner, "enable", post_form(JOIN))
        .await
        .refused(StatusCode::CONFLICT);
    assert_eq!(fixture.stored(), before);
    assert_eq!(
        get_info(fixture.identity(true, None), "whoami").await,
        json!({
            "mode":"on", "caller":{"kind":"owner", "account":{
                "id":linked.id().as_str(), "role":"admin", "username":"Ada"
            }}, "projectId":"demo", "setupAllowed":false, "workspaceSyncAllowed":true,
        })
    );
}

#[tokio::test]
async fn whoami_uses_the_injected_snapshot_even_if_the_store_changes() {
    let fixture = Fixture::new();
    let signed_in = fixture.bootstrap();
    let account = fixture.identity(false, Some(signed_in.token().as_str()));
    let mut anonymous = fixture.identity(false, None);
    anonymous.project = None;
    anonymous.root = None;
    fs::write(fixture.temp.path().join("multiuser.json"), b"broken store").unwrap();
    assert_eq!(
        get_info(account, "whoami").await,
        json!({
            "mode":"on", "caller":{"kind":"account", "account":{
                "id":signed_in.account().id().as_str(), "role":"admin", "username":"Ada"
            }}, "projectId":"demo", "setupAllowed":false, "workspaceSyncAllowed":true,
        })
    );
    assert_eq!(
        get_info(anonymous.clone(), "whoami").await,
        json!({
            "mode":"on", "caller":{"kind":"unauthenticated"}, "projectId":null, "setupAllowed":false,
            "workspaceSyncAllowed":false,
        })
    );
    anonymous.caller = Caller::Owner;
    send(anonymous, "whoami", Request::new(Body::empty()))
        .await
        .refused(StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn sign_in_and_sign_out_preserve_mount_and_revoke_only_the_current_session() {
    let fixture = Fixture::new();
    let existing = fixture.bootstrap();
    let browser = fixture.project_browser();
    let before = fixture.stored();
    for bad_form in [
        "username=Ada&password=not-it",
        "username=Nora&password=not-it",
    ] {
        let failed = send(browser.clone(), "login", post_form(bad_form)).await;
        failed.redirect("/p/demo/#/sign-in?error=invalid");
        assert!(!failed.headers.contains_key(header::SET_COOKIE));
    }
    let invalid = send(
        browser.clone(),
        "login",
        post_form(&format!("{LOGIN}&role=admin")),
    )
    .await;
    invalid.refused(StatusCode::BAD_REQUEST);
    assert!(!invalid.body.contains("exact"));
    assert_eq!(fixture.stored(), before);
    let page = send(browser, "login", post_form(LOGIN)).await;
    let token = page.session("/p/demo/");
    assert_eq!(
        fixture
            .accounts
            .session_account(token)
            .unwrap()
            .unwrap()
            .id(),
        existing.account().id()
    );
    let mut active = fixture.identity(false, Some(token));
    active.mount = "/p/demo/".into();
    let logout = send(active, "logout", with_cookie(post_form(""), token)).await;
    logout.redirect("/p/demo/#/sign-in");
    assert_eq!(
        logout.headers[header::SET_COOKIE],
        "refact_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
    );
    assert!(fixture.accounts.session_account(token).unwrap().is_none());
    assert!(fixture
        .accounts
        .session_account(existing.token().as_str())
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn disabled_accounts_reject_actions_without_altering_preserved_state_or_cookies() {
    let fixture = Fixture::new();
    let existing = fixture.bootstrap();
    let invite = fixture.issue_invite(InviteRole::Admin);
    let reset = fixture
        .accounts
        .issue_reset_link(existing.account().id(), SystemTime::now())
        .unwrap();
    let reset = format!("reset/{}", reset.as_str());
    fixture
        .accounts
        .set_mode(AdministrationActor::VerifiedHostOwner, StoreMode::Off)
        .unwrap();
    let before = fixture.stored();
    let off = fixture.identity(true, None);
    assert!(!off.setup_allowed);
    for (path, body) in [
        ("login", LOGIN),
        ("logout", ""),
        ("disable", ""),
        (invite.as_str(), JOIN),
        (reset.as_str(), "password=abcdefgh"),
    ] {
        send(
            off.clone(),
            path,
            with_cookie(post_form(body), existing.token().as_str()),
        )
        .await
        .refused(StatusCode::NOT_FOUND);
    }
    for path in [&invite, &reset] {
        send(off.clone(), path, Request::new(Body::empty()))
            .await
            .refused(StatusCode::NOT_FOUND);
    }
    send(off, "enable", post_form(JOIN))
        .await
        .refused(StatusCode::FORBIDDEN);
    assert_eq!(fixture.stored(), before);
}

#[tokio::test]
async fn remote_resume_requires_an_explicit_action_and_preserves_the_account() {
    let fixture = Fixture::new();
    let existing = fixture.bootstrap();
    fixture
        .accounts
        .set_mode(AdministrationActor::VerifiedHostOwner, StoreMode::Off)
        .unwrap();
    let browser = fixture.project_browser();
    let before = fixture.stored();
    assert_eq!(
        get_info(browser.clone(), "whoami").await,
        json!({
            "mode":"off", "caller":{"kind":"owner", "account":null},
            "projectId":"demo", "setupAllowed":false, "resumeAllowed":true,
            "workspaceSyncAllowed":false,
        })
    );
    let mut unavailable = browser.clone();
    unavailable.resume_allowed = false;
    send(unavailable, "enable", post_form("action=resume"))
        .await
        .refused(StatusCode::FORBIDDEN);
    for form in [
        "",
        "action=resume&action=resume",
        "action=resume&username=Bob",
        "action=enable",
    ] {
        send(browser.clone(), "enable", post_form(form))
            .await
            .refused(StatusCode::FORBIDDEN);
    }
    let oversized = format!("action=resume{}", "x".repeat(SIGN_IN_FORM_MAX_BYTES));
    send(browser.clone(), "enable", post_form(&oversized))
        .await
        .refused(StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fixture.stored(), before);

    let result = send(browser, "enable", post_form("action=resume")).await;
    result.redirect("/p/demo/");
    assert!(!result.headers.contains_key(header::SET_COOKIE));
    let state = fixture.accounts.state().unwrap();
    assert_eq!(state.mode(), StoreMode::On);
    assert_eq!(state.owner(), Some(existing.account().id()));
    assert_eq!(state.accounts().len(), 1);
    assert_eq!(
        fixture
            .accounts
            .sign_in("Ada", PASSWORD)
            .unwrap()
            .account()
            .id(),
        existing.account().id()
    );
}

#[tokio::test]
async fn only_a_still_authorized_admin_can_disable_and_accounts_are_retained() {
    let fixture = Fixture::new();
    let stale = fixture.bootstrap();
    let admin = fixture.identity(false, Some(stale.token().as_str()));
    let mut denied = admin.clone();
    denied.disable_allowed = false;
    send(denied, "disable", post_form(""))
        .await
        .refused(StatusCode::FORBIDDEN);
    fixture.accounts.sign_out(stale.token().as_str()).unwrap();
    send(admin, "disable", post_form(""))
        .await
        .refused(StatusCode::FORBIDDEN);
    assert_eq!(fixture.accounts.state().unwrap().mode(), StoreMode::On);

    let signed_in = fixture.accounts.sign_in("Ada", PASSWORD).unwrap();
    let active = fixture.identity(false, Some(signed_in.token().as_str()));
    let response = send(
        active,
        "disable",
        Request::post("/").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(response.status, StatusCode::NO_CONTENT);
    assert!(response.body.is_empty());
    let state = fixture.accounts.state().unwrap();
    assert_eq!(state.mode(), StoreMode::Off);
    assert_eq!(state.owner(), Some(stale.account().id()));
}

#[tokio::test]
async fn invite_is_project_bound_and_grants_are_published_before_sign_in() {
    let fixture = Fixture::new();
    fixture.bootstrap();
    let path = fixture.issue_invite(InviteRole::User(InviteAccess::Selected {
        keys: ["chat:conversation".to_owned()].into(),
    }));
    let mut other = fixture.identity(false, None);
    other.project = ProjectId::parse("other");
    let browser = fixture.project_browser();
    let before = fixture.stored();
    assert_eq!(
        get_info(other.clone(), &path).await,
        json!({"status":"unavailable"})
    );
    send(other, &path, post_form(JOIN))
        .await
        .refused(StatusCode::GONE);
    assert_eq!(
        get_info(browser.clone(), &path).await,
        json!({"status":"ready","role":"user","usesLeft":1})
    );
    send(browser.clone(), &path, post_form(LOGIN))
        .await
        .refused(StatusCode::CONFLICT);
    assert_eq!(fixture.stored(), before);

    let result = send(browser.clone(), &path, post_form(JOIN)).await;
    let token = result.session("/p/demo/");
    let account = fixture.accounts.session_account(token).unwrap().unwrap();
    assert_eq!(account.username().as_str(), "Bob");
    assert_eq!(account.role(), AccountRole::User);
    assert!(fixture
        .accounts
        .pending_grant(account.id())
        .unwrap()
        .is_none());
    let id = AccountId::new(account.id().as_str()).unwrap();
    let grants = GrantStore::new(fixture.temp.path()).unwrap();
    assert_eq!(
        grants.grant(&id).unwrap(),
        Some(Grant::Selected {
            keys: ["chat:conversation".parse().unwrap()].into(),
        })
    );
    assert_eq!(
        get_info(browser.clone(), &path).await,
        json!({"status":"unavailable"})
    );
    send(browser, &path, post_form(JOIN))
        .await
        .refused(StatusCode::GONE);
    send(
        fixture.identity(false, Some(token)),
        "disable",
        post_form(""),
    )
    .await
    .refused(StatusCode::FORBIDDEN);
    assert_eq!(fixture.accounts.state().unwrap().mode(), StoreMode::On);
}

#[tokio::test]
async fn grant_failure_never_returns_a_session_or_allows_a_provisional_login() {
    let fixture = Fixture::new();
    fixture.bootstrap();
    let path = fixture.issue_invite(InviteRole::User(InviteAccess::Everything {}));
    fs::write(fixture.temp.path().join(".refact"), "not a directory").unwrap();
    let reply = send(fixture.project_browser(), &path, post_form(JOIN)).await;
    reply.refused(StatusCode::SERVICE_UNAVAILABLE);
    assert!(!reply.body.contains(&path));
    assert_eq!(
        fixture
            .accounts
            .sign_in("Bob", "another password")
            .unwrap_err(),
        SignInError::Denied
    );
}

#[tokio::test]
async fn reset_is_password_only_one_time_and_invalidates_existing_sessions() {
    let fixture = Fixture::new();
    let first = fixture.bootstrap();
    let second = fixture.accounts.sign_in("Ada", PASSWORD).unwrap();
    let code = fixture
        .accounts
        .issue_reset_link(first.account().id(), SystemTime::now())
        .unwrap();
    let path = format!("reset/{}", code.as_str());
    let browser = fixture.project_browser();
    let before = fixture.stored();
    assert_eq!(
        get_info(browser.clone(), &path).await,
        json!({"status":"ready","account":"Ada"})
    );
    for invalid in [LOGIN, "password=", "password=a&password=b", "password=%ff"] {
        let refused = send(browser.clone(), &path, post_form(invalid)).await;
        refused.refused(StatusCode::BAD_REQUEST);
        assert!(!refused.body.contains(code.as_str()));
    }
    let too_large = format!("password={}", "x".repeat(SIGN_IN_FORM_MAX_BYTES));
    send(browser.clone(), &path, post_form(&too_large))
        .await
        .refused(StatusCode::PAYLOAD_TOO_LARGE);
    let json_form = Request::post("/")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    send(browser.clone(), &path, json_form)
        .await
        .refused(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(fixture.stored(), before);

    let reply = send(
        browser.clone(),
        &path,
        post_form("password=new%26value+123"),
    )
    .await;
    reply.redirect("/p/demo/#/sign-in");
    assert!(!reply.headers.contains_key(header::SET_COOKIE));
    for old in [&first, &second] {
        assert!(fixture
            .accounts
            .session_account(old.token().as_str())
            .unwrap()
            .is_none());
    }
    assert_eq!(
        get_info(browser.clone(), &path).await,
        json!({"status":"unavailable"})
    );
    send(browser, &path, post_form("password=aDifferentPassword"))
        .await
        .refused(StatusCode::GONE);
    let new = fixture.accounts.sign_in("Ada", "new&value 123").unwrap();
    assert_eq!(new.account().id(), first.account().id());
}

#[tokio::test]
async fn persistence_errors_do_not_redirect_or_set_cookies_or_echo_form_data() {
    let fixture = Fixture::new();
    let existing = fixture.bootstrap();
    let browser = fixture.identity(false, Some(existing.token().as_str()));
    let reset = fixture
        .accounts
        .issue_reset_link(existing.account().id(), SystemTime::now())
        .unwrap();
    let path = format!("reset/{}", reset.as_str());
    let before = fixture.stored();
    let lock = fixture.temp.path().join("multiuser.json.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(lock).unwrap();
    for (action, request) in [
        ("login", post_form(LOGIN)),
        (
            "logout",
            with_cookie(post_form(""), existing.token().as_str()),
        ),
        ("disable", post_form("")),
        (path.as_str(), post_form("password=exact%2Bvalue+123")),
    ] {
        let reply = send(browser.clone(), action, request).await;
        reply.refused(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.body, "Account service unavailable. Try again later.");
    }
    assert_eq!(fixture.stored(), before);
    fs::write(fixture.temp.path().join("multiuser.json"), b"invalid").unwrap();
    for action in ["invite/not-a-code", path.as_str()] {
        send(browser.clone(), action, Request::new(Body::empty()))
            .await
            .refused(StatusCode::SERVICE_UNAVAILABLE);
    }
}
