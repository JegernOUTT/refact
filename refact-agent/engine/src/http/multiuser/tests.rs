use std::time::SystemTime;

use axum::http::HeaderValue;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use axum::{Extension, Router};
use refact_auth_core::{InviteAccess, InviteExpiry, InviteRole};
use tower::ServiceExt;

use super::*;

async fn app() -> AppState {
    AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await
}

fn browser(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        format!("refact_session={token}").parse().unwrap(),
    );
    headers
}

async fn caller(Extension(identity): Extension<RequestIdentity>) -> Response {
    assert_eq!(
        current_account().as_ref().map(|a| a.id().clone()),
        identity.account().map(|a| a.id().clone())
    );
    Json(identity.whoami().unwrap()).into_response()
}

async fn public_caller(
    Extension(identity): Extension<RequestIdentity>,
    headers: HeaderMap,
) -> Response {
    assert!(identity.actor().is_none() && identity.session.is_none());
    assert!(!identity.disable_allowed);
    assert!(!headers.contains_key(header::COOKIE));
    assert!(!headers.contains_key(header::AUTHORIZATION));
    caller(Extension(identity)).await
}

fn router(app: AppState) -> Router {
    Router::new().nest(
        "/v1",
        Router::new()
            .route("/auth/whoami", get(caller))
            .route("/auth/enable", post(caller))
            .route("/shared/:code", get(public_caller))
            .route("/browser/project/viewer/release", post(caller))
            .route("/browser/start", post(caller))
            .route("/auth/login", post(caller))
            .route("/tools", get(caller))
            .route("/users", get(caller))
            .route("/exec/spawn", post(caller))
            .route("/not-registered", get(caller))
            .route("/access/check", post(caller))
            .route("/knowledge/read-memory", post(caller))
            .route("/code-intel/overview", get(caller))
            .layer(from_fn_with_state(app, enforce)),
    )
}

fn request(method: Method, path: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .uri(format!("/v1{path}"))
        .method(method)
        .header(header::HOST, "workspace.test:8001")
        .header(header::ORIGIN, "http://workspace.test:8001")
        .extension(ConnectInfo(
            "192.0.2.40:3030".parse::<SocketAddr>().unwrap(),
        ));
    if let Some(token) = token {
        builder.headers_mut().unwrap().extend(browser(token));
    }
    builder.body(Body::empty()).unwrap()
}

async fn json(response: Response) -> serde_json::Value {
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn disabled_requests_preserve_existing_behavior_and_do_not_bootstrap_accounts() {
    let state = app().await;
    let file = state.gcx.config_dir.join("multiuser.json");
    let router = router(state);
    let mut action = request(Method::POST, "/exec/spawn", None);
    action.headers_mut().remove(header::ORIGIN);
    let response = router.clone().oneshot(action).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        json(response).await,
        serde_json::json!({"mode":"off","caller":{"kind":"owner","account":null}})
    );
    let enable = router
        .oneshot(request(Method::POST, "/auth/enable", None))
        .await
        .unwrap();
    assert_eq!(enable.status(), DENIED);
    assert!(!file.exists());
}

#[tokio::test]
async fn live_store_transitions_apply_on_the_next_request_and_retire_old_streams() {
    let state = app().await;
    let store = account_store(&state).unwrap();
    let old = read_identity(store.clone(), false, None).unwrap();
    let router = router(state);
    assert!(old.revalidate().await);
    let session = store
        .bootstrap_first_admin_session("Alina", "temporary password")
        .unwrap();
    assert!(!old.revalidate().await);
    let token = session.token().as_str();
    let admin = resolve(store.clone(), None, &browser(token), false)
        .await
        .unwrap();
    let owner = resolve(
        store.clone(),
        Some("127.0.0.1:7777".parse().unwrap()),
        &HeaderMap::new(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(owner.caller, Caller::Owner);
    assert_eq!(owner.account().unwrap().id(), session.account().id());
    assert!(admin.revalidate().await);
    let admin_response = router
        .clone()
        .oneshot(request(Method::GET, "/users", Some(token)))
        .await
        .unwrap();
    assert_eq!(admin_response.status(), StatusCode::OK);
    let who = json(admin_response).await;
    assert_eq!(who["caller"]["kind"], "account");
    assert_eq!(who["caller"]["account"]["username"], "Alina");
    for path in ["/exec/spawn", "/browser/project/viewer/release"] {
        let response = router
            .clone()
            .oneshot(request(Method::POST, path, Some(token)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(json(response).await, who);
    }
    for (method, path) in [
        (Method::POST, "/browser/start"),
        (Method::GET, "/not-registered"),
        (Method::POST, "/access/check"),
    ] {
        assert_eq!(
            router
                .clone()
                .oneshot(request(method, path, Some(token)))
                .await
                .unwrap()
                .status(),
            DENIED,
            "{path}"
        );
    }
    let second = store.sign_in("Alina", "temporary password").unwrap();
    let other = resolve(
        store.clone(),
        None,
        &browser(second.token().as_str()),
        false,
    )
    .await
    .unwrap();
    assert_ne!(admin.principal_id(), other.principal_id());
    store.sign_out(token).unwrap();
    assert!(!admin.revalidate().await);
    assert!(other.revalidate().await);
    assert!(owner.revalidate().await);
    let after = router
        .oneshot(request(Method::GET, "/users", Some(token)))
        .await
        .unwrap();
    assert_eq!(after.status(), StatusCode::UNAUTHORIZED);
    assert!(!after.headers().contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(
        json(after).await,
        serde_json::json!({"code":"unauthorized"})
    );
    assert!(current_account().is_none());
}

#[tokio::test]
async fn member_rights_are_rechecked_in_the_real_nested_router() {
    let state = app().await;
    let store = account_store(&state).unwrap();
    store
        .bootstrap_first_admin("Alina", "temporary password")
        .unwrap();
    let root = crate::test_paths::tempdir();
    *state.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().to_owned()];
    let project = ProjectId::parse("test-project").unwrap();
    let now = SystemTime::now();
    let invite = store
        .issue_invite(
            &project,
            InviteRole::User(InviteAccess::Everything {}),
            1,
            InviteExpiry::OneDay,
            now,
        )
        .unwrap();
    let redeemed = store
        .redeem_invite(
            invite.code().as_str(),
            &project,
            "Nika",
            "another password",
            now,
        )
        .unwrap();
    let token = redeemed.session().token().as_str();
    let router = router(state);
    let pending = router
        .clone()
        .oneshot(request(Method::GET, "/tools", Some(token)))
        .await
        .unwrap();
    assert_eq!(pending.status(), StatusCode::UNAUTHORIZED);
    assert!(store
        .complete_pending_grant(redeemed.grant().unwrap())
        .unwrap());
    let grants = crate::event_bus_core::grant_store::GrantStore::new(root.path()).unwrap();
    let member_id = AccountId::new(redeemed.session().account().id().as_str()).unwrap();
    for path in ["/tools", "/code-intel/overview"] {
        let response = router
            .clone()
            .oneshot(request(Method::GET, path, Some(token)))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            DENIED,
            "no grant in this project: {path}"
        );
    }
    grants
        .replace(
            &member_id,
            Some(refact_runtime_api::resource_access::Grant::Selected {
                keys: Default::default(),
            }),
        )
        .unwrap();
    for (method, path, status) in [
        (Method::GET, "/tools", StatusCode::OK),
        (Method::GET, "/users", DENIED),
        (Method::GET, "/code-intel/overview", StatusCode::OK),
        (Method::POST, "/knowledge/read-memory", DENIED),
        (Method::POST, "/exec/spawn", DENIED),
        (Method::POST, "/browser/project/viewer/release", DENIED),
        (Method::GET, "/not-registered", DENIED),
    ] {
        let response = router
            .clone()
            .oneshot(request(method, path, Some(token)))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{path}");
    }
    grants.replace(&member_id, None).unwrap();
    let after = router
        .clone()
        .oneshot(request(Method::GET, "/code-intel/overview", Some(token)))
        .await
        .unwrap();
    assert_eq!(after.status(), DENIED);
    let mut other_site = request(Method::POST, "/auth/login", None);
    other_site.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("http://other.test"),
    );
    assert_eq!(
        router.clone().oneshot(other_site).await.unwrap().status(),
        DENIED
    );
    assert_eq!(
        router
            .oneshot(request(Method::POST, "/auth/login", None))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn setup_and_resume_follow_account_state_not_the_browser_host() {
    let state = app().await;
    let accounts = account_store(&state).unwrap();
    let host = Some("127.0.0.1:1234".parse().unwrap());
    let headers = HeaderMap::new();
    let initial = resolve(accounts.clone(), host, &headers, false)
        .await
        .unwrap();
    assert!(initial.setup_allowed && !initial.resume_allowed);
    let peer = Some("192.0.2.5:8080".parse().unwrap());
    let remote = resolve(accounts.clone(), peer, &headers, false)
        .await
        .unwrap();
    assert!(remote.setup_allowed && !remote.resume_allowed);
    accounts
        .bootstrap_first_admin("Alina", "temporary password")
        .unwrap();
    let active = resolve(accounts.clone(), host, &headers, false)
        .await
        .unwrap();
    assert!(!active.setup_allowed && !active.resume_allowed);
    accounts
        .set_mode(
            AdministrationActor::VerifiedHostOwner,
            refact_auth_core::MultiUserMode::Off,
        )
        .unwrap();
    let preserved = resolve(accounts.clone(), host, &headers, false)
        .await
        .unwrap();
    assert!(!preserved.setup_allowed && preserved.resume_allowed);
    let remote = resolve(accounts, peer, &headers, false).await.unwrap();
    assert!(!remote.setup_allowed && remote.resume_allowed);
}

#[tokio::test]
async fn remote_setup_accepts_the_project_origin_but_not_another_site() {
    let state = app().await;
    let root = crate::test_paths::tempdir();
    *state.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().to_owned()];
    let router = router(state);
    let mut same_site = request(Method::POST, "/auth/enable", None);
    same_site
        .headers_mut()
        .insert("forwarded", HeaderValue::from_static("for=192.0.2.13"));
    assert_eq!(
        router.clone().oneshot(same_site).await.unwrap().status(),
        StatusCode::OK
    );
    for origin in [None, Some("http://other.test")] {
        let mut req = request(Method::POST, "/auth/enable", None);
        req.headers_mut().remove(header::ORIGIN);
        if let Some(origin) = origin {
            req.headers_mut()
                .insert(header::ORIGIN, HeaderValue::from_static(origin));
        }
        assert_eq!(router.clone().oneshot(req).await.unwrap().status(), DENIED);
    }
}

#[tokio::test]
async fn only_direct_ide_owners_can_read_identity_from_the_webview() {
    let state = app().await;
    let store = account_store(&state).unwrap();
    let router = router(state);
    for enabled in [false, true] {
        if enabled {
            store
                .bootstrap_first_admin("Alina", "temporary password")
                .unwrap();
        }
        for origin in ["vscode-webview://extension-123", "http://refactai"] {
            let ide = |method, path| {
                let mut req = request(method, path, None);
                req.extensions_mut()
                    .insert(ConnectInfo("127.0.0.1:4000".parse::<SocketAddr>().unwrap()));
                req.headers_mut()
                    .insert(header::ORIGIN, HeaderValue::from_static(origin));
                req
            };
            for method in [Method::GET, Method::HEAD] {
                let reply = router
                    .clone()
                    .oneshot(ide(method.clone(), "/auth/whoami"))
                    .await
                    .unwrap();
                assert_eq!(reply.status(), StatusCode::OK);
                if method == Method::GET {
                    let who = json(reply).await;
                    assert_eq!(who["caller"]["kind"], "owner");
                    assert_eq!(who["mode"], if enabled { "on" } else { "off" });
                }
            }
            let mut forwarded = ide(Method::GET, "/auth/whoami");
            forwarded
                .headers_mut()
                .insert("forwarded", HeaderValue::from_static("for=192.0.2.3"));
            assert_eq!(
                router.clone().oneshot(forwarded).await.unwrap().status(),
                DENIED
            );
            if enabled {
                assert_eq!(
                    router
                        .clone()
                        .oneshot(ide(Method::POST, "/auth/login"))
                        .await
                        .unwrap()
                        .status(),
                    DENIED
                );
            }
        }
    }
}

#[tokio::test]
async fn rejected_browser_project_forwarding_preserves_the_browser_error_contract() {
    let router = router(app().await);
    let mut req = request(Method::POST, "/browser/project/viewer/release", None);
    req.headers_mut()
        .insert(WORKER_FORWARD_HEADER, HeaderValue::from_static("invalid"));
    let response = router.oneshot(req).await.unwrap();
    assert_eq!(response.status(), DENIED);
    assert_eq!(json(response).await["code"], "untrusted_caller");
}

#[test]
fn custom_browser_host_does_not_switch_principal_between_get_and_post() {
    let local = Some("127.0.0.1:8000".parse().unwrap());
    for (host, owner) in [
        ("workspace.test:8001", false),
        ("192.0.2.13:8001", false),
        ("localhost:8001", true),
        ("127.0.0.1:8001", true),
        ("[::1]:8001", true),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static(host));
        assert_eq!(direct_owner(local, &headers, false), owner, "GET {host}");
        headers.insert(header::ORIGIN, format!("http://{host}").parse().unwrap());
        assert_eq!(direct_owner(local, &headers, false), owner, "POST {host}");
    }
}

#[test]
fn host_privileges_are_bound_to_the_observed_connection() {
    let local = Some("127.0.0.1:8000".parse().unwrap());
    let other = Some("192.0.2.3:8000".parse().unwrap());
    let mut headers = HeaderMap::new();
    assert!(direct_owner(local, &headers, false));
    assert!(!direct_owner(None, &headers, false));
    assert!(!direct_owner(other, &headers, false));
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("vscode-webview://extension-123"),
    );
    assert!(direct_owner(local, &headers, false));
    headers.insert("forwarded", HeaderValue::from_static("for=192.0.2.3"));
    assert!(!direct_owner(local, &headers, false));
    headers.remove("forwarded");
    headers.insert(header::ORIGIN, HeaderValue::from_static("null"));
    assert!(!direct_owner(local, &headers, false));
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://localhost:8000"),
    );
    assert!(direct_owner(local, &headers, false));
    headers.append(
        header::ORIGIN,
        HeaderValue::from_static("http://localhost:8000"),
    );
    assert!(!direct_owner(local, &headers, false));
    assert!(direct_owner(other, &headers, true));
}

#[test]
fn daemon_assertions_require_the_bound_transport_and_project() {
    let local = Some("127.0.0.1:8000".parse().unwrap());
    let mut headers = HeaderMap::new();
    headers.insert(CALLER_HEADER, HeaderValue::from_static("owner"));
    assert_eq!(
        forwarded_caller(&headers, local, "project", Some("fixture")),
        Err(DENIED)
    );
    headers.insert(PROJECT_HEADER, HeaderValue::from_static("project"));
    headers.insert(WORKER_FORWARD_HEADER, HeaderValue::from_static("fixture"));
    assert_eq!(
        forwarded_caller(&headers, local, "project", Some("fixture")),
        Ok(Some("owner"))
    );
    assert_eq!(
        forwarded_caller(&headers, None, "project", Some("fixture")),
        Err(DENIED)
    );
    assert_eq!(
        forwarded_caller(&headers, local, "other", Some("fixture")),
        Err(DENIED)
    );
    assert_eq!(
        forwarded_caller(&headers, local, "project", None),
        Err(DENIED)
    );
    headers.append(CALLER_HEADER, HeaderValue::from_static("owner"));
    assert_eq!(
        forwarded_caller(&headers, local, "project", Some("fixture")),
        Err(DENIED)
    );
}

#[tokio::test]
async fn shared_read_has_no_ambient_account_or_host_authority() {
    let state = app().await;
    let store = account_store(&state).unwrap();
    let signed = store
        .bootstrap_first_admin_session("Alina", "temporary password")
        .unwrap();
    let token = signed.token().as_str();
    let router = router(state);
    for (local, cookie) in [(true, Some(token)), (false, None), (false, Some(token))] {
        let mut read = request(Method::GET, "/shared/link", cookie);
        read.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("https://viewer.test"),
        );
        if local {
            read.extensions_mut()
                .insert(ConnectInfo("127.0.0.1:4000".parse::<SocketAddr>().unwrap()));
            read.headers_mut().remove(header::ORIGIN);
        }
        read.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer test"),
        );
        let response = router.clone().oneshot(read).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json(response).await,
            serde_json::json!({"mode":"on", "caller":{"kind":"unauthenticated"}})
        );
    }
    let response = router
        .oneshot(request(Method::GET, "/users", Some(token)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json(response).await["caller"]["account"]["role"], "admin");
}

#[tokio::test]
async fn forwarded_batch_returns_only_bound_resources_and_rechecks_grants_and_sessions() {
    use crate::event_bus_core::{grant_store::GrantStore, project_access::ProjectAccess};
    use crate::tasks::storage;
    use refact_runtime_api::resource_access::Grant;
    use serde_json::json;

    let state = app().await;
    let root = crate::test_paths::tempdir();
    *state.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().to_owned()];
    let accounts = account_store(&state).unwrap();
    accounts
        .bootstrap_first_admin("Alina", "temporary password")
        .unwrap();
    let grants = GrantStore::new(root.path()).unwrap();
    let project = ProjectId::parse("test-project").unwrap();
    let private = storage::create_task(state.gcx.clone(), "Private")
        .await
        .unwrap();
    let shared = storage::create_task(state.gcx.clone(), "Shared")
        .await
        .unwrap();
    let now = SystemTime::now();
    let invite = accounts
        .issue_invite(
            &project,
            InviteRole::User(InviteAccess::Selected {
                keys: [format!("task:{}", shared.id)].into(),
            }),
            1,
            InviteExpiry::OneDay,
            now,
        )
        .unwrap();
    let user = ProjectAccess::new(&accounts, &project, &grants)
        .accept_invite(invite.code().as_str(), "Nika", "another password", now)
        .unwrap();
    let id = AccountId::new(user.session().account().id().as_str()).unwrap();
    let token = user.session().token().as_str();
    let mut identity = RequestIdentity::for_test(
        accounts.clone(),
        root.path().to_owned(),
        project,
        false,
        Some(token),
    );
    let query = || {
        Json(
            serde_json::from_value::<CheckRequest>(json!({
                "chatIds":["missing-chat"], "taskIds":[private.id,shared.id,"missing-task"]
            }))
            .unwrap(),
        )
    };
    assert_eq!(
        check_access(State(state.clone()), Extension(identity.clone()), query())
            .await
            .unwrap_err(),
        DENIED
    );
    identity.forwarded = true;
    let batch = || check_access(State(state.clone()), Extension(identity.clone()), query());
    let project_only = || {
        check_access(
            State(state.clone()),
            Extension(identity.clone()),
            Json(CheckRequest {
                chat_ids: vec![],
                task_ids: vec![],
            }),
        )
    };
    assert_eq!(
        batch().await.unwrap().0,
        json!({"project":true,"chats":[],"tasks":[shared.id]})
    );
    grants
        .replace(
            &id,
            Some(Grant::Selected {
                keys: Default::default(),
            }),
        )
        .unwrap();
    assert_eq!(
        batch().await.unwrap().0,
        json!({"project":true,"chats":[],"tasks":[]})
    );
    assert_eq!(project_only().await.unwrap().0["project"], true);
    grants.replace(&id, None).unwrap();
    assert_eq!(project_only().await.unwrap().0["project"], false);
    accounts.sign_out(token).unwrap();
    assert_eq!(batch().await.unwrap_err(), DENIED);
    assert_eq!(project_only().await.unwrap_err(), DENIED);
}

#[tokio::test]
async fn unreadable_account_state_does_not_enable_off_mode() {
    let state = app().await;
    tokio::fs::write(state.gcx.config_dir.join("multiuser.json"), b"{")
        .await
        .unwrap();
    let response = router(state)
        .oneshot(request(Method::GET, "/tools", None))
        .await
        .unwrap();
    assert_eq!(response.status(), UNAVAILABLE);
    assert_eq!(
        json(response).await,
        serde_json::json!({"code":"unavailable"})
    );
}
