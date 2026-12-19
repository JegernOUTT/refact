//! End-to-end collaboration routes through the real router and multi-user middleware: actor
//! stamping, project scoping, member discovery, inbox filtering, revocation and knowledge
//! promotion. Every request goes through `/v1` exactly as the GUI sends it.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use refact_core::chat_types::ChatMessage;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http::routers::make_refact_http_server;

struct Browser<'a> {
    app: &'a Router,
    cookie: Option<String>,
}

impl<'a> Browser<'a> {
    fn new(app: &'a Router) -> Self {
        Self {
            app,
            cookie: None,
        }
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Response {
        let mut builder = Request::builder()
            .uri(format!("/v1/{path}"))
            .extension(ConnectInfo(
                "192.0.2.10:4000".parse::<SocketAddr>().unwrap(),
            ))
            .method(method)
            .header(header::HOST, "refact.test")
            .header(header::ORIGIN, "http://refact.test");
        if let Some(cookie) = &self.cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        let body = match body {
            None => Body::empty(),
            Some(Value::String(form)) => {
                builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                Body::from(form)
            }
            Some(body) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&body).unwrap())
            }
        };
        self.app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn ok(&self, method: Method, path: &str, body: Option<Value>) -> Value {
        let response = self.call(method.clone(), path, body).await;
        let status = response.status();
        let cache = response.headers().get(header::CACHE_CONTROL).cloned();
        let value = json_body(response).await;
        assert_eq!(status, StatusCode::OK, "{method} {path}: {value}");
        if path.contains("collaboration") {
            // Per-account projections must never be cached by a browser or proxy.
            assert_eq!(cache.unwrap(), "no-store", "{method} {path}");
        }
        value
    }

    async fn status(&self, method: Method, path: &str, body: Option<Value>) -> StatusCode {
        self.call(method, path, body).await.status()
    }

    async fn submit(&mut self, path: &str, form: &str) {
        let response = self.call(Method::POST, path, Some(json!(form))).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{path}");
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .expect("session issued");
        let pair = cookie.to_str().unwrap().split(';').next().unwrap();
        self.cookie = Some(pair.to_owned());
    }
}

async fn json_body(response: Response) -> Value {
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn app_with_project() -> (tempfile::TempDir, AppState) {
    let project = refact_lsp::test_paths::tempdir();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
    let app = AppState::from_gcx(gcx).await;
    refact_lsp::chat::open_chat_buddy_fixture::seed_model(&app).await;
    (project, app)
}

async fn chat_with_message(app: &AppState, browser: &Browser<'_>, request: &str) -> String {
    let created = browser
        .ok(
            Method::POST,
            "chats",
            Some(json!({"client_request_id": request})),
        )
        .await;
    let chat_id = created["chat_id"].as_str().unwrap().to_owned();
    let mut message = ChatMessage::new("user".into(), "Which checkpoint are we evaluating?".into());
    message.message_id = "m1".into();
    app.chat
        .sessions
        .committed_session(&chat_id)
        .unwrap()
        .lock()
        .await
        .add_message(message);
    chat_id
}

fn reply(request_id: &str, body: &str, mentions: &[&str]) -> Value {
    json!({"type":"reply", "request_id":request_id, "message_id":"m1", "body":body, "mentions":mentions})
}

fn replies(snapshot: &Value) -> Vec<Value> {
    snapshot["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|thread| thread["message_id"] == "m1")
        .flat_map(|thread| thread["replies"].as_array().unwrap().clone())
        .collect()
}

fn names(snapshot: &Value) -> Vec<String> {
    snapshot["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| member["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn local_owner_collaborates_without_multi_user_mode() {
    let (_project, app) = app_with_project().await;
    let router = make_refact_http_server(app.clone());
    let owner = Browser::new(&router);
    let chat = chat_with_message(&app, &owner, "local").await;
    let path = format!("chats/{chat}/collaboration");

    let snapshot = owner.ok(Method::GET, &path, None).await;
    assert_eq!(snapshot["chat_id"], chat);
    assert_eq!(snapshot["me"]["id"], "local-owner");
    assert_eq!(snapshot["me"]["kind"], "user");
    assert_eq!(snapshot["members"], json!([snapshot["me"].clone()]));

    let first = owner
        .ok(Method::POST, &path, Some(reply("r1", "Checkpoint 27", &[])))
        .await;
    let posted = replies(&first);
    assert_eq!(posted.len(), 1, "{first}");
    assert_eq!(posted[0]["author"]["id"], "local-owner");
    let retried = owner
        .ok(Method::POST, &path, Some(reply("r1", "Checkpoint 27", &[])))
        .await;
    assert_eq!(
        replies(&retried).len(),
        1,
        "a retried request must not duplicate"
    );

    let mut forged = reply("r2", "Mallory says hi", &[]);
    forged["author"] = json!({"id":"someone", "name":"Mallory", "kind":"user"});
    let response = owner.call(Method::POST, &path, Some(forged)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(json_body(response).await["error"]
        .as_str()
        .unwrap()
        .contains("author"));
    for invalid in [
        json!({"type":"edit_message", "request_id":"r3"}),
        json!({"type":"reply", "message_id":"m1", "body":"no request id"}),
        json!(["not", "an", "object"]),
    ] {
        assert_eq!(
            owner
                .status(Method::POST, &path, Some(invalid.clone()))
                .await,
            StatusCode::BAD_REQUEST,
            "{invalid}"
        );
    }
    assert_eq!(replies(&owner.ok(Method::GET, &path, None).await).len(), 1);

    let elsewhere = format!("chats/{}/collaboration", uuid::Uuid::new_v4());
    let response = owner.call(Method::GET, &elsewhere, None).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(json_body(response).await["error"].is_string());
    assert_eq!(
        owner
            .status(Method::POST, &elsewhere, Some(reply("r4", "x", &[])))
            .await,
        StatusCode::NOT_FOUND
    );
    assert!(owner.ok(Method::GET, "collaboration/inbox", None).await["items"].is_array());
    for method in [Method::PUT, Method::DELETE] {
        assert_eq!(
            owner.status(method, &path, None).await,
            StatusCode::METHOD_NOT_ALLOWED
        );
    }
}

#[tokio::test]
async fn members_see_only_chats_they_can_open_and_lose_them_on_revocation() {
    let (project, app) = app_with_project().await;
    let router = make_refact_http_server(app.clone());
    let mut admin = Browser::new(&router);
    admin
        .submit("auth/enable", "username=Alina&password=a")
        .await;
    let whoami = admin.ok(Method::GET, "auth/whoami", None).await;
    let admin_id = whoami["caller"]["account"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let project_id = whoami["projectId"].clone();
    let chat = chat_with_message(&app, &admin, "shared").await;
    let path = format!("chats/{chat}/collaboration");

    let mut member = Browser::new(&router);
    let mut outsider = Browser::new(&router);
    for (browser, name, keys) in [
        (&mut member, "Nika", vec![format!("chat:{chat}")]),
        (&mut outsider, "Omar", vec![]),
    ] {
        let invite = admin
            .call(
                Method::POST,
                "users/invites",
                Some(json!({
                    "projectId": project_id, "uses":1, "expiry":"1d", "role":"user",
                    "access": {"mode":"selected", "keys":keys}
                })),
            )
            .await;
        assert_eq!(invite.status(), StatusCode::CREATED);
        let code = json_body(invite).await["code"].as_str().unwrap().to_owned();
        browser
            .submit(
                &format!("auth/invite/{code}"),
                &format!("username={name}&password=member-password"),
            )
            .await;
    }
    let member_id = member.ok(Method::GET, "auth/whoami", None).await["caller"]["account"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let seen = member.ok(Method::GET, &path, None).await;
    assert_eq!(seen["me"]["id"], member_id);
    assert_eq!(seen["me"]["name"], "Nika");
    assert_eq!(names(&seen), ["Alina", "Nika"]);
    for listed in seen["members"].as_array().unwrap() {
        assert_eq!(listed.as_object().unwrap().len(), 3, "{listed}");
    }
    assert_eq!(
        names(&admin.ok(Method::GET, &path, None).await),
        ["Alina", "Nika"]
    );
    assert_eq!(
        outsider.status(Method::GET, &path, None).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        outsider
            .status(Method::POST, &path, Some(reply("o1", "let me in", &[])))
            .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        Browser::new(&router).status(Method::GET, &path, None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        Browser::new(&router)
            .status(Method::GET, "collaboration/inbox", None)
            .await,
        StatusCode::UNAUTHORIZED
    );

    let asked = member
        .ok(
            Method::POST,
            &path,
            Some(reply("n1", "@Alina which checkpoint?", &[&admin_id])),
        )
        .await;
    let question = replies(&asked);
    assert_eq!(question.len(), 1, "{asked}");
    assert_eq!(question[0]["author"]["id"], member_id);
    let answered = admin
        .ok(
            Method::POST,
            &path,
            Some(reply("a1", "@Nika fern-27", &[&member_id])),
        )
        .await;
    let answer_id = replies(&answered)[1]["id"].as_str().unwrap().to_owned();
    let inbox = member.ok(Method::GET, "collaboration/inbox", None).await;
    assert!(
        inbox["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["chat_id"] == chat),
        "{inbox}"
    );
    assert!(
        outsider.ok(Method::GET, "collaboration/inbox", None).await["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["chat_id"] != chat)
    );

    let proposed = member
        .ok(
            Method::POST,
            &path,
            Some(json!({
                "type":"propose", "request_id":"p1", "message_id":"m1",
                "body":"Evaluate checkpoint fern-27", "sources":[answer_id], "scope":"chat"
            })),
        )
        .await;
    let decision_id = proposed["decisions"][0]["id"].as_str().unwrap().to_owned();
    admin
        .ok(
            Method::POST,
            &path,
            Some(json!({
                "type":"resolve", "request_id":"p2", "decision_id":decision_id, "status":"accepted"
            })),
        )
        .await;
    let save = |request_id: &str| json!({"type":"save_knowledge", "request_id":request_id, "decision_id":decision_id});
    let refused = member.call(Method::POST, &path, Some(save("k0"))).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(json_body(refused).await["error"].is_string());
    let mut extra = save("k1");
    extra["path"] = json!("/etc/passwd");
    assert_eq!(
        admin.status(Method::POST, &path, Some(extra)).await,
        StatusCode::BAD_REQUEST
    );
    admin.ok(Method::POST, &path, Some(save("k1"))).await;
    admin.ok(Method::POST, &path, Some(save("k2"))).await;
    let knowledge = project.path().join(".refact/knowledge");
    let saved: Vec<_> = std::fs::read_dir(&knowledge).unwrap().collect();
    assert_eq!(
        saved.len(),
        1,
        "a repeated save must not duplicate the entry"
    );

    let change = format!("access/users/{member_id}");
    let revoke = json!({"grant":{"mode":"selected","keys":[]}});
    assert_eq!(
        admin.status(Method::PUT, &change, Some(revoke)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        member.status(Method::GET, &path, None).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        member
            .status(Method::POST, &path, Some(reply("n2", "still here?", &[])))
            .await,
        StatusCode::FORBIDDEN
    );
    let inbox = member.ok(Method::GET, "collaboration/inbox", None).await;
    assert!(
        inbox["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["chat_id"] != chat),
        "{inbox}"
    );
    assert_eq!(names(&admin.ok(Method::GET, &path, None).await), ["Alina"]);
    assert_eq!(
        admin
            .status(
                Method::POST,
                &format!("users/{member_id}/sign-out-everywhere"),
                None
            )
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        member
            .status(Method::GET, "collaboration/inbox", None)
            .await,
        StatusCode::UNAUTHORIZED
    );
}
