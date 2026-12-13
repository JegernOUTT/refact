use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use refact_auth_core::AccountStore;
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

    async fn get(&self, path: &str) -> Value {
        let response = self.call(Method::GET, path, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        body(response).await
    }

    async fn submit(&mut self, path: &str, form: &str) {
        let response = self.call(Method::POST, path, Some(json!(form))).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/");
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .expect("session issued");
        assert!(cookie.is_sensitive());
        let pair = cookie.to_str().unwrap().split(';').next().unwrap();
        assert!(pair.starts_with("refact_session="));
        self.cookie = Some(pair.to_owned());
    }
}

async fn body(response: Response) -> Value {
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn real_account_routes_publish_starting_access_and_revoke_it_on_the_same_client() {
    let project = refact_lsp::test_paths::tempdir();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
    let app = AppState::from_gcx(gcx).await;
    refact_lsp::chat::open_chat_buddy_fixture::seed_model(&app).await;
    let router = make_refact_http_server(app.clone());
    let mut admin = Browser::new(&router);
    let mut member = Browser::new(&router);
    let before = admin.get("auth/whoami").await;
    assert_eq!(before["mode"], "off");
    assert_eq!(before["setupAllowed"], true);
    admin
        .submit("auth/enable", "username=Alina&password=a")
        .await;
    let first = admin.get("auth/whoami").await;
    assert_eq!(first["caller"]["kind"], "account");
    assert_eq!(first["caller"]["account"]["role"], "admin");
    assert_eq!(first["setupAllowed"], false);
    assert_eq!(
        member.get("auth/whoami").await["caller"]["kind"],
        "unauthenticated"
    );
    let mut returning = Browser::new(&router);
    returning
        .submit("auth/login", "username=Alina&password=a")
        .await;
    assert_eq!(returning.get("auth/whoami").await, first);
    let project_id = first["projectId"].as_str().unwrap();
    let task = admin
        .call(
            Method::POST,
            "tasks",
            Some(json!({"name":"Shared research"})),
        )
        .await;
    assert_eq!(task.status(), StatusCode::OK);
    let task = body(task).await;
    assert_eq!(task["created_by"], first["caller"]["account"]["id"]);
    let id = task["id"].as_str().unwrap();
    let key = format!("task:{id}");
    let protected = format!("task/{id}/memories");
    let invite = admin
        .call(
            Method::POST,
            "users/invites",
            Some(json!({
                "projectId": project_id, "uses":1, "expiry":"1d", "role":"user",
                "access": {"mode":"selected", "keys":[key]}
            })),
        )
        .await;
    assert_eq!(invite.status(), StatusCode::CREATED);
    let issued = body(invite).await;
    let code = issued["code"].as_str().unwrap();
    let invite_path = format!("auth/invite/{code}");
    member
        .submit(&invite_path, "username=Nika&password=member-password")
        .await;
    let current = member.get("auth/whoami").await;
    let account = current["caller"]["account"]["id"].as_str().unwrap();
    assert_eq!(current["caller"]["account"]["role"], "user");
    assert_eq!(
        member.call(Method::GET, "users", None).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        member.call(Method::GET, &protected, None).await.status(),
        StatusCode::OK
    );
    let other = Browser::new(&router);
    let replay = other
        .call(
            Method::POST,
            &invite_path,
            Some(json!("username=Other&password=member-password")),
        )
        .await;
    assert_eq!(replay.status(), StatusCode::GONE);
    assert!(!replay.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        admin.get("users").await["accounts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let change = format!("access/users/{account}");
    for (keys, allowed) in [(vec![], false), (vec![key], true)] {
        let grant = json!({"grant":{"mode":"selected","keys":keys}});
        assert_eq!(
            member
                .call(Method::PUT, &change, Some(grant.clone()))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let updated = admin.call(Method::PUT, &change, Some(grant)).await;
        assert_eq!(updated.status(), StatusCode::NO_CONTENT);
        let status = member.call(Method::GET, &protected, None).await.status();
        assert_eq!(
            status,
            if allowed {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        );
    }
    let own_task = member
        .call(Method::POST, "tasks", Some(json!({"name":"My work"})))
        .await;
    assert_eq!(own_task.status(), StatusCode::OK);
    let own_task = body(own_task).await;
    assert_eq!(own_task["created_by"], account);
    let create = member
        .call(
            Method::POST,
            "chats",
            Some(json!({
                "client_request_id":"create-chat", "title":"My draft"
            })),
        )
        .await;
    assert_eq!(create.status(), StatusCode::OK);
    let created = body(create).await;
    let chat_id = created["chat_id"].as_str().unwrap();
    let command_path = format!("chats/{chat_id}/commands");
    let session = app.chat.sessions.committed_session(chat_id).unwrap();
    assert_eq!(
        session
            .lock()
            .await
            .thread
            .created_by
            .as_ref()
            .unwrap()
            .as_str(),
        account
    );
    let open = json!({"client_request_id":"first-open", "type":"open_chat"});
    let opened = member
        .call(Method::POST, &command_path, Some(open.clone()))
        .await;
    assert_eq!(opened.status(), StatusCode::OK);
    assert_eq!(body(opened).await["status"], "existing");
    session
        .lock()
        .await
        .queue_processor_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let request = json!({
        "type":"user_message", "client_request_id":"first-send", "client_message_id":"text-1",
        "content":"My first message", "author":{"id":first["caller"]["account"]["id"], "name":"Alina", "at_ms":0}
    });
    let sent = member
        .call(Method::POST, &command_path, Some(request))
        .await;
    assert_eq!(sent.status(), StatusCode::ACCEPTED);
    {
        let live = session.lock().await;
        let queued = live
            .command_queue
            .iter()
            .find(|item| item.client_request_id == "first-send")
            .unwrap();
        let author = queued.author.as_ref().unwrap();
        assert_eq!(author.id, account);
        assert_eq!(author.name, "Nika");
        assert!(author.at_ms > 0);
        assert_eq!(live.thread.created_by.as_ref().unwrap().as_str(), account);
    }
    let unknown = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        member
            .call(
                Method::POST,
                &format!("chats/{unknown}/commands"),
                Some(open)
            )
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(app.chat.sessions.committed_session(&unknown).is_none());
    for kind in ["deliver_messages", "restore_messages"] {
        let request = json!({"client_request_id":"banned", "type":kind, "messages":[]});
        assert_eq!(
            member
                .call(Method::POST, &command_path, Some(request))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let grant = json!({"grant":{"mode":"selected","keys":[]}});
    assert_eq!(
        admin.call(Method::PUT, &change, Some(grant)).await.status(),
        StatusCode::NO_CONTENT
    );
    let choices = admin.get("access/users").await;
    for key in [
        format!("task:{}", own_task["id"].as_str().unwrap()),
        format!("chat:{chat_id}"),
    ] {
        let choice = choices["choices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["key"] == key)
            .unwrap();
        assert_eq!(choice["ownerAccountId"], account);
    }
    let own_read = format!("task/{}/memories", own_task["id"].as_str().unwrap());
    assert_eq!(
        member.call(Method::GET, &own_read, None).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        member.call(Method::GET, &protected, None).await.status(),
        StatusCode::FORBIDDEN
    );
    let revoke = admin
        .call(
            Method::POST,
            &format!("users/{account}/sign-out-everywhere"),
            None,
        )
        .await;
    assert_eq!(revoke.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        member.call(Method::GET, &protected, None).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        admin.call(Method::GET, &protected, None).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn member_branch_requires_a_fresh_destination_at_admission_and_commit() {
    use refact_core::chat_types::ChatMessage;
    use refact_lsp::chat::queue::command_handlers::{handle_queue_command, QueueCommandOutcome};

    let project = refact_lsp::test_paths::tempdir();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
    let store = AccountStore::new(gcx.config_dir.join("multiuser.json")).unwrap();
    let app = AppState::from_gcx(gcx).await;
    refact_lsp::chat::open_chat_buddy_fixture::seed_model(&app).await;
    let router = make_refact_http_server(app.clone());
    store
        .bootstrap_first_admin("Alina", "fixture-password")
        .unwrap();
    let mut admin = Browser::new(&router);
    admin
        .submit("auth/login", "username=Alina&password=fixture-password")
        .await;
    let create = |id: &str| Some(json!({"client_request_id":id}));
    let source = admin.call(Method::POST, "chats", create("source")).await;
    assert_eq!(source.status(), StatusCode::OK);
    let source = body(source).await["chat_id"].as_str().unwrap().to_owned();
    let mut original = ChatMessage::new("user".into(), "Shared source".into());
    original.message_id = "original".into();
    app.chat
        .sessions
        .committed_session(&source)
        .unwrap()
        .lock()
        .await
        .add_message(original);
    let invite = admin.call(Method::POST, "users/invites", Some(json!({
        "projectId":admin.get("auth/whoami").await["projectId"], "uses":1, "expiry":"1d", "role":"user",
        "access":{"mode":"selected", "keys":[format!("chat:{source}")]}
    }))).await;
    assert_eq!(invite.status(), StatusCode::CREATED);
    let invite = body(invite).await;
    let mut member = Browser::new(&router);
    member
        .submit(
            &format!("auth/invite/{}", invite["code"].as_str().unwrap()),
            "username=Nika&password=member-password",
        )
        .await;
    for scenario in ["existing", "changed", "unused"] {
        let response = member.call(Method::POST, "chats", create(scenario)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let id = body(response).await["chat_id"].as_str().unwrap().to_owned();
        let target = app.chat.sessions.committed_session(&id).unwrap();
        let previous_owner = target.lock().await.thread.created_by.clone().unwrap();
        let private = || ChatMessage::new("user".into(), "Private destination".into());
        if scenario == "existing" {
            target.lock().await.add_message(private());
        }
        target
            .lock()
            .await
            .queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let response = member.call(Method::POST, &format!("chats/{id}/commands"), Some(json!({
            "type":"branch_from_chat", "client_request_id":"branch", "source_chat_id":source,
            "up_to_message_id":"original", "member_owner":null
        }))).await;
        if scenario == "existing" {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(target.lock().await.command_queue.is_empty());
        } else {
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let command = target.lock().await.command_queue.pop_front().unwrap();
            if scenario == "changed" {
                target.lock().await.add_message(private());
            }
            let result = handle_queue_command(app.clone(), target.clone(), command).await;
            assert_eq!(
                result == QueueCommandOutcome::Finished,
                scenario == "unused"
            );
        }
        let session = target.lock().await;
        assert_eq!(session.messages.len(), 1);
        if scenario == "unused" {
            assert_eq!(session.thread.parent_id.as_ref(), Some(&source));
            assert_eq!(session.thread.root_chat_id.as_ref(), Some(&source));
            assert!(session.thread.created_by.is_none());
            assert_eq!(
                session.messages[0].content.content_text_only(),
                "Shared source"
            );
        } else {
            assert!(session.thread.parent_id.is_none());
            assert!(session.thread.is_ownership_root());
            assert_eq!(session.thread.created_by.as_ref(), Some(&previous_owner));
            assert_eq!(
                session.messages[0].content.content_text_only(),
                "Private destination"
            );
        }
    }
}
