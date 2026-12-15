use std::net::{SocketAddr, TcpListener};
use std::time::Duration;

use reqwest::{header, Client, Method, Response, StatusCode};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::app_state::AppState;
use crate::http::routers::make_refact_http_server;

struct Server {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    fn start(app: AppState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = axum::Server::from_tcp(listener).unwrap().serve(
            make_refact_http_server(app).into_make_service_with_connect_info::<SocketAddr>(),
        );
        let task = tokio::spawn(async move { server.await.unwrap() });
        Self {
            address,
            task,
        }
    }

    fn client(&self, host: bool) -> Browser {
        Browser {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap(),
            address: self.address,
            authority: if host {
                self.address.to_string()
            } else {
                "refact.test".into()
            },
            cookie: None,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Browser {
    client: Client,
    address: SocketAddr,
    authority: String,
    cookie: Option<String>,
}

impl Browser {
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .client
            .request(method, format!("http://{}/v1/{path}", self.address))
            .header(header::HOST, &self.authority)
            .header(header::ORIGIN, format!("http://{}", self.authority));
        if let Some(cookie) = &self.cookie {
            request.header(header::COOKIE, cookie)
        } else {
            request
        }
    }

    async fn account(&mut self, path: &str, username: &str) {
        let response = self
            .request(Method::POST, path)
            .form(&[("username", username), ("password", "fixture-password")])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{path}");
        self.cookie = Some(
            response.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_owned(),
        );
    }

    async fn get(&self, path: &str) -> Value {
        ok(self.request(Method::GET, path).send().await.unwrap()).await
    }

    fn save(
        &self,
        id: &str,
        name: &str,
        revision: u64,
        tabs: &[String],
    ) -> reqwest::RequestBuilder {
        self.request(Method::PUT, &format!("workspaces/{id}"))
            .json(&json!({
                "revision":revision, "name":name, "layout":layout(tabs),
            }))
    }

    async fn list(&self) -> Response {
        self.request(Method::GET, "workspaces")
            .send()
            .await
            .unwrap()
    }

    async fn remove(&self, id: &str, revision: u64) -> StatusCode {
        self.request(
            Method::DELETE,
            &format!("workspaces/{id}?revision={revision}"),
        )
        .send()
        .await
        .unwrap()
        .status()
    }
}

async fn ok(response: Response) -> Value {
    let status = response.status();
    if status != StatusCode::OK {
        panic!(
            "expected 200, got {status}: {}",
            response.text().await.unwrap()
        );
    }
    response.json().await.unwrap()
}

fn layout(tabs: &[String]) -> Value {
    json!({"tabs":tabs, "activeTabId":tabs.first(), "groups":{}})
}

async fn project_app(root: &std::path::Path) -> AppState {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.into()];
    AppState::from_gcx(gcx).await
}

#[tokio::test]
async fn concurrent_workspace_clients_cannot_overwrite_resurrect_or_cross_projects() {
    let project = refact_lsp::test_paths::tempdir();
    let server = Server::start(project_app(project.path()).await);
    let a = server.client(true);
    let b = server.client(true);
    assert_eq!(a.get("auth/whoami").await["workspaceSyncAllowed"], true);
    let remote = server.client(false);
    let identity = remote.get("auth/whoami").await;
    assert_eq!(identity["caller"]["kind"], "owner");
    assert_eq!(identity["workspaceSyncAllowed"], false);
    assert_eq!(a.get("workspaces").await, json!({"workspaces":[]}));
    assert!(!project.path().join(".refact/workspaces.json").exists());
    let missing = a.save("missing", "Missing", 4, &[]).send().await.unwrap();
    assert_eq!(missing.status(), StatusCode::CONFLICT);
    assert_eq!(remote.list().await.status(), StatusCode::UNAUTHORIZED);
    let cross_origin = a
        .request(Method::GET, "workspaces")
        .header(header::ORIGIN, "http://foreign.test")
        .send()
        .await
        .unwrap();
    assert!(matches!(
        cross_origin.status(),
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
    ));

    let wide: Vec<_> = (0..264).map(|i| format!("chat:closed_{i}")).collect();
    let first = ok(a
        .save("initial", "  First  ", 0, &wide)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(
        first,
        json!({"id":"initial","name":"First","revision":1,"layout":layout(&wide)})
    );
    let default = ok(a.save("default", "Default", 0, &[]).send().await.unwrap()).await;
    assert_eq!(default["revision"], 1);
    assert_eq!(
        a.save("default", "Renamed", 1, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(a.remove("default", 1).await, StatusCode::FORBIDDEN);
    assert_eq!(
        a.save("other", "fIRsT", 0, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        a.save("other", "DEFAULT", 0, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        b.save("initial", "Cannot replace", 0, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        a.request(Method::PUT, "workspaces/too-big")
            .header(header::CONTENT_TYPE, "application/json")
            .body(" ".repeat(2 * 1024 * 1024 + 1))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        a.request(Method::PUT, "workspaces/unknown")
            .json(&json!({
                "revision":0,"name":"No","layout":layout(&[]),"owner":"spoofed",
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let (left, right) = tokio::join!(
        a.save("initial", "Left", 1, &[]).send(),
        b.save("initial", "Right", 1, &[]).send()
    );
    let (left, right) = (left.unwrap(), right.unwrap());
    let winner = match (left.status(), right.status()) {
        (StatusCode::OK, StatusCode::CONFLICT) => ok(left).await,
        (StatusCode::CONFLICT, StatusCode::OK) => ok(right).await,
        statuses => panic!("one winner required, got {statuses:?}"),
    };
    assert_eq!(winner["revision"], 2);
    assert_eq!(
        b.get("workspaces").await,
        json!({"workspaces":[winner, default]})
    );
    assert_eq!(a.remove("initial", 1).await, StatusCode::CONFLICT);
    assert_eq!(a.remove("initial", 2).await, StatusCode::NO_CONTENT);
    drop(server);
    let restarted = Server::start(project_app(project.path()).await);
    let a = restarted.client(true);
    assert_eq!(a.get("workspaces").await, json!({"workspaces":[default]}));
    for revision in [0, 2] {
        assert_eq!(
            a.save("initial", "Recreate", revision, &[])
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
    }
    assert_eq!(a.remove("initial", 2).await, StatusCode::CONFLICT);
    let recreated_name = ok(a.save("new-id", "First", 0, &[]).send().await.unwrap()).await;
    assert_eq!(recreated_name["id"], "new-id");
    let other = refact_lsp::test_paths::tempdir();
    let other = Server::start(project_app(other.path()).await);
    assert_eq!(
        other.client(true).get("workspaces").await,
        json!({"workspaces":[]})
    );
}

#[tokio::test]
async fn legacy_default_follows_only_its_creator_across_sessions_and_projects() {
    let first = refact_lsp::test_paths::tempdir();
    let other = refact_lsp::test_paths::tempdir();
    let app = project_app(first.path()).await;
    let server = Server::start(app.clone());
    let mut admin = server.client(false);
    admin.account("auth/enable", "Admin").await;
    let who = admin.get("auth/whoami").await;
    let id = &who["caller"]["account"]["id"];
    assert!(id.is_string());
    let legacy = json!({"id":"default", "name":"Default", "revision":7, "layout":layout(&["git:main".into()])});
    let named = json!({"id":"team", "name":"Team", "revision":4, "layout":layout(&[])});
    for (project, creator) in [(first.path(), id), (other.path(), &Value::Null)] {
        let dir = project.join(".refact");
        std::fs::create_dir_all(&dir).unwrap();
        let catalog = json!({"version":1, "records":[
            {"workspace":legacy, "creator":creator}, {"workspace":named, "creator":null}
        ], "retired":["retired"]});
        std::fs::write(dir.join("workspaces.json"), catalog.to_string()).unwrap();
    }
    assert_eq!(
        admin.get("workspaces").await,
        json!({"workspaces":[legacy,named]})
    );
    let updated = ok(admin
        .save("default", "Default", 7, &[])
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(updated["revision"], 8);
    drop(server);
    let restarted = Server::start(app.clone());
    let mut another_device = restarted.client(false);
    another_device.account("auth/login", "Admin").await;
    assert_eq!(
        another_device.get("workspaces").await,
        json!({"workspaces":[updated,named]})
    );
    assert_eq!(
        another_device
            .save("retired", "Retired", 0, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![other.path().into()];
    assert_eq!(
        another_device.get("workspaces").await,
        json!({"workspaces":[named]})
    );
    let other_default = ok(another_device
        .save("default", "Default", 0, &[])
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(other_default["revision"], 1);
    assert_eq!(
        another_device.get("workspaces").await,
        json!({"workspaces":[named,other_default]})
    );
    let single = Server::start(project_app(other.path()).await);
    assert_eq!(
        single.client(true).get("workspaces").await,
        json!({"workspaces":[legacy,named]})
    );
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![first.path().into()];
    assert_eq!(
        another_device.get("workspaces").await,
        json!({"workspaces":[updated,named]})
    );
}

#[tokio::test]
async fn workspace_visibility_and_mutations_follow_fresh_verified_accounts_and_resource_grants() {
    let project = refact_lsp::test_paths::tempdir();
    let server = Server::start(project_app(project.path()).await);
    let mut admin = server.client(false);
    admin.account("auth/enable", "Admin").await;
    let who = admin.get("auth/whoami").await;
    assert_eq!(who["workspaceSyncAllowed"], true);
    let admin_id = who["caller"]["account"]["id"].as_str().unwrap();
    let admin_fence = format!("on:admin:{admin_id}");
    let anonymous = server.client(false);
    assert_eq!(
        anonymous.get("auth/whoami").await["workspaceSyncAllowed"],
        false
    );
    assert_eq!(
        anonymous
            .request(Method::GET, "workspaces?token=not-a-session")
            .header("x-refact-workspace-caller", &admin_fence)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let mut resources = Vec::new();
    for name in ["Granted task", "Private task"] {
        let task = ok(admin
            .request(Method::POST, "tasks")
            .json(&json!({"name":name}))
            .send()
            .await
            .unwrap())
        .await;
        resources.push(format!("task:{}", task["id"].as_str().unwrap()));
    }
    let [shared, private] = resources.as_slice() else {
        panic!("missing tasks")
    };
    let invite = admin
        .request(Method::POST, "users/invites")
        .json(&json!({
            "projectId":who["projectId"], "uses":1, "expiry":"1d", "role":"user",
            "access":{"mode":"selected", "keys":[shared]},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(invite.status(), StatusCode::CREATED);
    let invite: Value = invite.json().await.unwrap();
    let mut member = server.client(false);
    member
        .account(
            &format!("auth/invite/{}", invite["code"].as_str().unwrap()),
            "Member",
        )
        .await;
    let who = member.get("auth/whoami").await;
    assert_eq!(who["workspaceSyncAllowed"], true);
    let member_id = who["caller"]["account"]["id"].as_str().unwrap();
    let member_fence = format!("on:user:{member_id}");
    assert_eq!(member.get("workspaces").await, json!({"workspaces":[]}));
    let admin_default = ok(admin
        .save("default", "Default", 0, std::slice::from_ref(shared))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(admin_default["revision"], 1);
    assert_eq!(member.get("workspaces").await, json!({"workspaces":[]}));
    let member_default = ok(member
        .save("default", "Default", 0, &[])
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(member_default["revision"], 1);
    let before = member.list().await.headers()[header::ETAG].clone();
    let private_default = ok(admin
        .save("default", "Default", 1, std::slice::from_ref(private))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(private_default["revision"], 2);
    assert_eq!(
        admin.get("workspaces").await,
        json!({"workspaces":[private_default]})
    );
    assert_eq!(
        member
            .request(Method::GET, "workspaces")
            .header(header::IF_NONE_MATCH, before)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        member
            .save("default", "Default", 1, std::slice::from_ref(private))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let member_default = ok(member
        .save("default", "Default", 1, std::slice::from_ref(shared))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(member_default["revision"], 2);
    assert_eq!(member.remove("default", 2).await, StatusCode::FORBIDDEN);
    assert_eq!(
        admin.get("workspaces").await,
        json!({"workspaces":[private_default]})
    );

    ok(admin
        .save("admin-empty", "Admin empty", 0, &[])
        .send()
        .await
        .unwrap())
    .await;
    let shared_record = ok(admin
        .save("shared", "Shared", 0, std::slice::from_ref(shared))
        .send()
        .await
        .unwrap())
    .await;
    let mixed = vec![shared.clone(), private.clone()];
    let hidden = ok(admin
        .save("mixed", "Mixed Secret", 0, &mixed)
        .send()
        .await
        .unwrap())
    .await;
    let before = member.list().await;
    assert_eq!(before.headers()[header::CACHE_CONTROL], "private, no-store");
    let tag = before.headers()[header::ETAG].clone();
    assert_eq!(
        ok(before).await,
        json!({"workspaces":[member_default, shared_record]})
    );

    let get = || {
        member
            .request(Method::GET, "workspaces")
            .header(header::IF_NONE_MATCH, tag.clone())
    };
    assert_eq!(
        get()
            .header("x-refact-workspace-caller", &member_fence)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        get()
            .header("x-refact-workspace-caller", &admin_fence)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get()
            .header("x-refact-workspace-caller", &member_fence)
            .header("x-refact-workspace-caller", &member_fence)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        member
            .save("mixed", "Launder", 1, std::slice::from_ref(shared))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(member.remove("mixed", 1).await, StatusCode::FORBIDDEN);
    assert_eq!(
        member
            .save("new-private", "Cross Scope", 0, &mixed)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        admin
            .save("shared", "Lock out member", 1, &mixed)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        admin
            .save("shared", "Hide by clearing", 1, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        member
            .save("shared", "Wrong account", 1, std::slice::from_ref(shared))
            .header("x-refact-workspace-caller", &admin_fence)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        member
            .request(Method::DELETE, "workspaces/shared?revision=1")
            .header("x-refact-workspace-caller", &admin_fence)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(admin.get("workspaces").await["workspaces"][3], hidden);
    let changed = ok(member
        .save("shared", "Member edit", 1, std::slice::from_ref(shared))
        .header("x-refact-workspace-caller", &member_fence)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(changed["revision"], 2);
    let local = ok(member
        .save("member-empty", "Member empty", 0, &[])
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(admin.get("workspaces").await["workspaces"][2], changed);
    assert_eq!(
        member.get("workspaces").await,
        json!({"workspaces":[member_default, changed, local]})
    );
    let member_tag = member.list().await.headers()[header::ETAG].clone();
    assert_eq!(
        admin
            .request(Method::PUT, &format!("access/users/{member_id}"))
            .json(&json!({"grant":{"mode":"selected","keys":[]}}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        member
            .save("default", "Default", 2, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let revoked = member
        .request(Method::GET, "workspaces")
        .header(header::IF_NONE_MATCH, member_tag)
        .send()
        .await
        .unwrap();
    assert_eq!(
        ok(revoked).await,
        json!({"workspaces":[local], "defaultUnavailable":true})
    );
    assert_eq!(member.remove("shared", 2).await, StatusCode::FORBIDDEN);
    assert_eq!(
        member.get("auth/whoami").await["workspaceSyncAllowed"],
        true
    );

    let grants = refact_lsp::event_bus_core::grant_store::GrantStore::new(project.path()).unwrap();
    let account = refact_runtime_api::caller::AccountId::new(member_id).unwrap();
    grants.replace(&account, None).unwrap();
    assert_eq!(member.list().await.status(), StatusCode::FORBIDDEN);
    let revoked = member.get("auth/whoami").await;
    assert_eq!(revoked["caller"]["account"]["id"], member_id);
    assert_eq!(revoked["workspaceSyncAllowed"], false);
    std::fs::write(project.path().join(".refact/access.json"), b"broken").unwrap();
    assert_eq!(
        member
            .request(Method::GET, "auth/whoami")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn workspace_surfaces_obey_host_role_project_paths_and_file_privacy() {
    let project = refact_lsp::test_paths::tempdir();
    let app = project_app(project.path()).await;
    let server = Server::start(app.clone());
    let host = server.client(true);
    let mut admin = server.client(false);
    admin.account("auth/enable", "Admin").await;
    let browser = vec!["browser:FA21B833C949D34E087D04ABE7B4C582".into()];
    assert_eq!(
        admin
            .save("not-host", "Not host", 0, &browser)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let private = ok(host
        .save("host-board", "Host board", 0, &browser)
        .send()
        .await
        .unwrap())
    .await;
    let app_view = vec!["app:standalone:e0c17207-f11d-4a31-a264-036d4aebbdad".into()];
    let admin_view = ok(admin
        .save("app", "Admin app", 0, &app_view)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(
        admin.get("workspaces").await,
        json!({"workspaces":[admin_view]})
    );
    assert_eq!(
        host.get("workspaces").await,
        json!({"workspaces":[private, admin_view]})
    );

    let file = project.path().join("notes.md");
    std::fs::write(&file, "fixture").unwrap();
    let tabs = vec![format!("file:{}", file.display())];
    let files = ok(host.save("files", "Files", 0, &tabs).send().await.unwrap()).await;
    std::fs::remove_file(&file).unwrap();
    assert_eq!(host.get("workspaces").await["workspaces"][2], files);
    let outside = project.path().parent().unwrap().join("not-in-project.txt");
    let metadata = project.path().join(".refact/workspaces.json");
    for path in [outside, metadata] {
        let candidate = vec![format!("file:{}", path.display())];
        assert_eq!(
            host.save("outside", "Outside", 0, &candidate)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(host.remove("files", 1).await, StatusCode::NO_CONTENT);

    // The host and the initial admin are the same account, not collaborators.
    let converted = ok(host
        .save("app", "Host app", 1, &browser)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(converted["revision"], 2);
    assert_eq!(admin.get("workspaces").await, json!({"workspaces":[]}));

    let invite = admin
        .request(Method::POST, "users/invites")
        .json(&json!({
            "projectId":admin.get("auth/whoami").await["projectId"],
            "uses":1, "expiry":"1d", "role":"admin",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(invite.status(), StatusCode::CREATED);
    let invite: Value = invite.json().await.unwrap();
    let mut second_admin = server.client(false);
    second_admin
        .account(
            &format!("auth/invite/{}", invite["code"].as_str().unwrap()),
            "AnotherAdmin",
        )
        .await;
    let personal = ok(host
        .save("default", "Default", 0, &app_view)
        .send()
        .await
        .unwrap())
    .await;
    let metadata = format!(
        "file:{}",
        project.path().join(".refact/workspaces.json").display()
    );
    assert_eq!(
        admin
            .save("default", "Default", 1, &[metadata])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        admin.get("workspaces").await,
        json!({"workspaces":[personal]})
    );
    assert_eq!(
        second_admin.get("workspaces").await,
        json!({"workspaces":[]})
    );
    assert_eq!(
        second_admin
            .save("default", "Default", 1, &[])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let second = ok(second_admin
        .save("default", "Default", 0, &[])
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(
        admin.get("workspaces").await,
        json!({"workspaces":[personal]})
    );
    let updated = ok(host
        .save("default", "Default", 1, &browser)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(updated["revision"], 2);
    assert_eq!(
        admin.get("workspaces").await,
        json!({"workspaces":[], "defaultUnavailable":true})
    );
    let visible = ok(host
        .save("admin-visible", "Admin visible", 0, &app_view)
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(
        second_admin.get("workspaces").await,
        json!({"workspaces":[second, visible]})
    );
    assert_eq!(
        host.save("admin-visible", "Cannot make private", 1, &browser)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        second_admin.get("workspaces").await,
        json!({"workspaces":[second, visible]})
    );
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_redacts_a_newly_unsafe_file_without_losing_other_panes_or_recovery() {
    use std::os::unix::fs::symlink;

    use sha2::{Digest, Sha256};

    let project = refact_lsp::test_paths::tempdir();
    let outside = refact_lsp::test_paths::tempdir();
    let server = Server::start(project_app(project.path()).await);
    let host = server.client(true);
    let file = project.path().join("unsafe-after-save.txt");
    let marker = outside.path().join("not-in-project.txt");
    std::fs::write(&file, "original file").unwrap();
    std::fs::write(&marker, "unrelated file").unwrap();
    let file_tab = format!("file:{}", file.display());
    let layout = json!({
        "tabs":[file_tab], "activeTabId":file_tab,
        "groups":{file_tab.clone():{
            "root":{"kind":"split","id":"n0","dir":"row","sizes":[0.5,0.5],"children":[
                {"kind":"leaf","id":"n1","tabIds":[file_tab],"activeTabId":file_tab},
                {"kind":"leaf","id":"n2","tabIds":["git:main"],"activeTabId":"git:main"}
            ]},
            "focusedLeafId":"n1"
        }}
    });
    let write = ok(host
        .request(Method::PUT, "workspaces/mixed")
        .json(&json!({
            "name":"Mixed","revision":0,"layout":layout,
        }))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(write["layout"], layout);
    let tag = host.list().await.headers()[header::ETAG].clone();
    std::fs::remove_file(&file).unwrap();
    symlink(&marker, &file).unwrap();
    let projected = host
        .request(Method::GET, "workspaces")
        .header(header::IF_NONE_MATCH, tag)
        .send()
        .await
        .unwrap();
    assert_eq!(
        projected.status(),
        StatusCode::OK,
        "a stale ETag cannot hide a privacy change"
    );
    let new_tag = projected.headers()[header::ETAG].clone();
    let projected = ok(projected).await;
    let repaired = json!({
        "tabs":["git:main"],"activeTabId":"git:main",
        "groups":{"git:main":{"root":{"kind":"leaf","id":"n2","tabIds":["git:main"],"activeTabId":"git:main"},"focusedLeafId":"n2"}}
    });
    let expected_projection = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&repaired).unwrap())
    );
    assert_eq!(
        projected,
        json!({"workspaces":[{"id":"mixed","name":"Mixed","revision":1,"layout":repaired,"projection":expected_projection}]})
    );
    assert_eq!(
        host.request(Method::GET, "workspaces")
            .header(header::IF_NONE_MATCH, new_tag)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        host.request(Method::PUT, "workspaces/mixed")
            .json(&json!({
                "name":"Mixed","revision":1,"layout":layout,"projection":expected_projection,
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let stale_edit =
        json!({"name":"Renamed","revision":1,"layout":repaired,"projection":expected_projection});
    let projected_delete = format!("workspaces/mixed?revision=1&projection={expected_projection}");
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, "restored file").unwrap();
    assert_eq!(
        host.request(Method::PUT, "workspaces/mixed")
            .json(&stale_edit)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        host.request(Method::DELETE, &projected_delete)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(host.get("workspaces").await, json!({"workspaces":[write]}));

    std::fs::remove_file(&file).unwrap();
    symlink(&marker, &file).unwrap();
    assert_eq!(
        host.request(Method::PUT, "workspaces/mixed")
            .json(&json!({"name":"Mixed","revision":1,"layout":repaired}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(host.remove("mixed", 1).await, StatusCode::CONFLICT);
    assert_eq!(host.get("workspaces").await, projected);
    let write = ok(host
        .request(Method::PUT, "workspaces/mixed")
        .json(&json!({
            "name":"Mixed","revision":1,"layout":repaired,"projection":expected_projection,
        }))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(
        write,
        json!({"id":"mixed","name":"Mixed","revision":2,"layout":repaired})
    );
    assert_eq!(host.get("workspaces").await, json!({"workspaces":[write]}));

    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, "restored again").unwrap();
    let updated = ok(host
        .request(Method::PUT, "workspaces/mixed")
        .json(&json!({
            "name":"Mixed","revision":2,"layout":layout,
        }))
        .send()
        .await
        .unwrap())
    .await;
    assert_eq!(updated["revision"], 3);
    std::fs::remove_file(&file).unwrap();
    symlink(&marker, &file).unwrap();
    assert_eq!(
        host.request(
            Method::DELETE,
            &format!("workspaces/mixed?revision=3&projection={expected_projection}")
        )
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(host.get("workspaces").await, json!({"workspaces":[]}));
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "unrelated file");
}
