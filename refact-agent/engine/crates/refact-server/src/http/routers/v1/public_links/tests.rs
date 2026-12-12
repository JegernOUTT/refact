use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use refact_auth_core::{AccountStore, InviteAccess, InviteExpiry, InviteRole, ProjectId};
use refact_core::chat_types::ChatMessage;
use refact_lsp::chat::types::ChatSession;
use refact_lsp::event_bus_core::{grant_store::GrantStore, project_access::ProjectAccess};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tower::ServiceExt;

use crate::{app_state::AppState, http::routers::make_refact_http_server};

async fn call(
    router: &Router,
    method: Method,
    path: &str,
    session: Option<&str>,
    body: Value,
) -> Response {
    let mut request = Request::builder()
        .uri(format!("/v1/{path}"))
        .method(method)
        .extension(ConnectInfo(
            "192.0.2.73:3080".parse::<SocketAddr>().unwrap(),
        ))
        .header(header::HOST, "refact.test")
        .header(header::ORIGIN, "http://refact.test")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = session {
        request = request.header(header::COOKIE, format!("refact_session={token}"));
    }
    let request = request
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    router.clone().oneshot(request).await.unwrap()
}

async fn body(response: Response) -> Value {
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get(router: &Router, path: &str, session: Option<&str>) -> Response {
    call(router, Method::GET, path, session, Value::Null).await
}

#[tokio::test]
async fn mounted_public_routes_are_read_only_and_leave_ordinary_member_access_unchanged() {
    let root = refact_lsp::test_paths::tempdir();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().into()];
    let accounts = AccountStore::new(gcx.config_dir.join("multiuser.json")).unwrap();
    let app = AppState::from_gcx(gcx).await;
    for id in ["own", "private"] {
        let mut chat = ChatSession::new(id.into());
        chat.work_project_root = Some(root.path().into());
        chat.messages = vec![
            ChatMessage {
                message_id: "one".into(),
                ..ChatMessage::new("user".into(), id.into())
            },
            ChatMessage {
                message_id: "adjacent".into(),
                ..ChatMessage::new("assistant".into(), "not shared".into())
            },
        ];
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), Arc::new(Mutex::new(chat)));
    }
    let router = make_refact_http_server(app);
    assert_eq!(
        get(&router, "shares", None).await.status(),
        StatusCode::NOT_FOUND
    );
    let admin = accounts
        .bootstrap_first_admin_session("Alina", "fixture password")
        .unwrap();
    let admin = Some(admin.token().as_str());
    let info = body(get(&router, "auth/whoami", admin).await).await;
    let project = ProjectId::parse(info["projectId"].as_str().unwrap()).unwrap();
    let now = SystemTime::now();
    let invitation = accounts
        .issue_invite(
            &project,
            InviteRole::User(InviteAccess::Selected {
                keys: ["chat:own".into()].into(),
            }),
            1,
            InviteExpiry::OneDay,
            now,
        )
        .unwrap();
    let grants = GrantStore::new(root.path()).unwrap();
    let member = ProjectAccess::new(&accounts, &project, &grants)
        .accept_invite(invitation.code().as_str(), "Nika", "member password", now)
        .unwrap();
    let member = Some(member.session().token().as_str());
    let own = "chats/own/messages/one";
    let other = "chats/private/messages/adjacent";
    assert_eq!(get(&router, own, member).await.status(), StatusCode::OK);
    assert_eq!(
        get(&router, other, member).await.status(),
        StatusCode::FORBIDDEN
    );
    let request = json!({"kind":"message","id":"one","chatId":"private"});
    for (token, status) in [
        (None, StatusCode::UNAUTHORIZED),
        (member, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(get(&router, "shares", token).await.status(), status);
        assert_eq!(
            call(&router, Method::POST, "shares", token, request.clone())
                .await
                .status(),
            status
        );
    }
    for invalid in [
        json!({"kind":"message","id":"one"}),
        json!({"kind":"chat","id":"private","projectId":"untrusted"}),
        json!({"kind":"app", "id":uuid::Uuid::new_v4(),"mode":"live"}),
        json!({"kind":"chat","id":"../private"}),
    ] {
        assert_eq!(
            call(&router, Method::POST, "shares", admin, invalid)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let created = call(&router, Method::POST, "shares", admin, request).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(created.headers()[header::CACHE_CONTROL], "no-store");
    let grant = body(created).await;
    let code = grant["code"].as_str().unwrap();
    let id = grant["id"].as_str().unwrap();
    assert_eq!(code.len(), 64);
    assert_ne!(code, id);
    let read = format!("shared/{code}");
    let remove = format!("shares/{id}");
    assert_eq!(
        body(get(&router, "shares", admin).await).await,
        json!({"links":[{"id":id,"kind":"message","chatId":"private","targetId":"one","mode":"snapshot"}]})
    );
    for session in [None, member, admin] {
        let response = get(&router, &read, session).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        assert_eq!(
            body(response).await,
            json!({"kind":"message","mode":"snapshot","messages":[{"role":"user","text":"private"}]})
        );
        assert_eq!(
            get(&router, &format!("{read}?id=adjacent"), session)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert!(!call(
            &router,
            Method::POST,
            &read,
            session,
            json!({"action":"run"})
        )
        .await
        .status()
        .is_success());
    }
    assert_eq!(
        get(&router, &format!("shared/{id}"), None).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&router, other, Some(code)).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &router,
            Method::POST,
            "apps/commands",
            Some(code),
            json!({"type":"invoke"})
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&router, Method::DELETE, &remove, member, Value::Null)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(get(&router, &read, None).await.status(), StatusCode::OK);
    assert_eq!(
        call(&router, Method::DELETE, &remove, admin, Value::Null)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    for session in [None, member, admin] {
        assert_eq!(
            get(&router, &read, session).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        body(get(&router, "shares", admin).await).await,
        json!({"links":[]})
    );
    assert_eq!(get(&router, own, member).await.status(), StatusCode::OK);
    assert_eq!(
        get(&router, other, member).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        body(get(&router, other, admin).await).await["content"],
        "not shared"
    );
}
