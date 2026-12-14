use super::tests::{fixture, remote, SseFeed};
use super::*;
use crate::daemon::server::make_router;
use serde_json::{json, Value};
use tower::ServiceExt;

const ORIGIN: &str = "http://refact.local:8488";

async fn open(router: &Router, path: &str, cookie: &str) -> (SseFeed, String) {
    let response = router
        .clone()
        .oneshot(remote(path, "GET", Body::empty(), Some(cookie), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut feed = SseFeed {
        body: response.into_body(),
        buffer: Vec::new(),
    };
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::Hello(hello),
        ..
    }) = feed.record().await
    else {
        panic!("expected hello");
    };
    (feed, hello.connection_id)
}

async fn send(router: &Router, path: &str, cookie: &str, body: Value) -> Response {
    router
        .clone()
        .oneshot(remote(
            path,
            "POST",
            Body::from(body.to_string()),
            Some(cookie),
            Some(ORIGIN),
        ))
        .await
        .unwrap()
}

fn notice(record: ControlRecord) -> WireRecord {
    WireRecord::Control(ControlEnvelope::new(record))
}

fn member_principal(
    state: &DaemonState,
    project: &str,
    member: &str,
) -> refact_lsp::event_bus::hub::Principal {
    let identity = RequestIdentity::for_test(
        state.accounts.clone(),
        state.daemon_dir.join("project"),
        refact_auth_core::ProjectId::parse(project).unwrap(),
        false,
        member.strip_prefix("refact_session="),
    );
    refact_lsp::event_bus::hub::Principal::new(format!(
        "daemon:multiuser:{}:{project}",
        identity.principal_id(),
    ))
}

async fn assert_revoked(feed: &mut SseFeed) {
    use hyper::body::HttpBody;
    assert_eq!(
        feed.record().await,
        notice(ControlRecord::Closing(Closing {
            code: ErrorCode::Revoked
        }))
    );
    assert!(timeout(Duration::from_secs(5), feed.body.data())
        .await
        .expect("revoked stream ends")
        .is_none());
}

#[tokio::test]
async fn enabling_accounts_retires_an_open_legacy_stream_before_queued_data() {
    let (_dir, state, project) = fixture().await;
    let router = make_router(state.clone(), 8488);
    let path = format!("/p/{project}/v1/event-bus");
    let cookie = format!(
        "refact_daemon_auth={}",
        crate::daemon::auth::project_cookie_value(&project, "fixture-auth")
    );
    let (mut feed, id) = open(&router, &path, &cookie).await;
    let key = worker_key(Topic::WorkerHealth, &project);
    let control = json!({"connection_id":id, "request_id":1, "replace":[key]});
    assert_eq!(
        send(&router, &format!("{path}/control"), &cookie, control)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        feed.record().await,
        notice(ControlRecord::SubscriptionAck(SubscriptionAck {
            request_id: 1,
            subscription_revision: 1
        }))
    );
    state
        .event_bus
        .hub
        .replace(Partition::Project, key, &json!({"secret":"legacy"}))
        .unwrap();
    state
        .accounts
        .bootstrap_first_admin("admin", "fixture-admin")
        .unwrap();
    state.event_bus.access_changed();
    assert_eq!(
        feed.record().await,
        notice(ControlRecord::Closing(Closing {
            code: ErrorCode::Revoked
        }))
    );
    assert!(state.event_bus.hub.current_keys(&id).is_empty());
}

fn key(topic: Topic, project: &str, chat: Option<&str>, resource: Option<&str>) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::Project {
            project_id: project.into(),
            chat_id: chat.map(str::to_owned),
            resource_id: resource.map(str::to_owned),
            variant: (topic == Topic::CodeintelStatus).then(|| "knowledge-graph-e30".into()),
        },
    }
}

fn problem(key: &TopicKey, code: ErrorCode, request_id: Option<u64>) -> WireRecord {
    notice(ControlRecord::TopicError(TopicError {
        topic: key.topic,
        scope: key.scope.clone(),
        code,
        request_id,
    }))
}

async fn denied(
    router: &Router,
    path: &str,
    cookie: &str,
    feed: &mut SseFeed,
    id: &str,
    key: &TopicKey,
) {
    let body = json!({"connection_id":id, "request_id":2, "replace":[key]});
    let response = send(router, path, cookie, body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{key:?}");
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"code":"unauthorized"})
    );
    assert_eq!(
        feed.record().await,
        problem(key, ErrorCode::Unauthorized, Some(2))
    );
}

fn accounts(state: &DaemonState, project: &str) -> (String, String, String) {
    use refact_auth_core::{InviteAccess, InviteExpiry, InviteRole, ProjectId};
    let store = &state.accounts;
    let admin = store
        .bootstrap_first_admin_session("admin", "fixture-admin")
        .unwrap();
    let now = std::time::SystemTime::UNIX_EPOCH;
    let project = ProjectId::parse(project).unwrap();
    let invite = store
        .issue_invite(
            &project,
            InviteRole::User(InviteAccess::Everything {}),
            1,
            InviteExpiry::Never,
            now,
        )
        .unwrap();
    let member = store
        .redeem_invite(
            invite.code().as_str(),
            &project,
            "member",
            "fixture-member",
            now,
        )
        .unwrap();
    assert!(store
        .complete_pending_grant(member.grant().unwrap())
        .unwrap());
    (
        format!("refact_session={}", admin.token().as_str()),
        format!("refact_session={}", member.session().token().as_str()),
        member.session().account().id().as_str().into(),
    )
}

#[derive(Clone)]
struct Worker {
    calls: Arc<parking_lot::Mutex<Vec<Value>>>,
    grants: Arc<parking_lot::Mutex<Value>>,
}

async fn worker(
    state: &DaemonState,
    project: &str,
    account: &str,
    session: &str,
) -> (Worker, tokio_util::task::AbortOnDropHandle<()>) {
    use crate::daemon::supervisor::WorkerState;
    use crate::daemon::proxy::WORKER_FORWARD_HEADER;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let supervisor = &state.supervisor;
    supervisor
        .set_test_worker_info(project, 42, WorkerState::Ready, "fixture-nonce")
        .await;
    supervisor
        .set_test_worker_http_port(project, listener.local_addr().unwrap().port())
        .await;
    let info = supervisor.worker_info(project).await.unwrap();
    let marker = supervisor.worker_forward_token(&info).await.unwrap();
    let stub = Worker {
        calls: Default::default(),
        grants: Arc::new(parking_lot::Mutex::new(
            json!({"project":true, "chats":["granted"], "tasks":["task"]}),
        )),
    };
    let calls = stub.calls.clone();
    let grants = stub.grants.clone();
    let label = format!("account:{account}");
    let project = project.to_owned();
    let session = session.to_owned();
    let worker = Router::new()
        .route(
            "/v1/access/check",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    if headers
                        .get(WORKER_FORWARD_HEADER)
                        .is_none_or(|v| v != marker.as_str())
                        || headers
                            .get("x-refact-project-id")
                            .is_none_or(|v| v != project.as_str())
                        || headers
                            .get("x-refact-multiuser-caller")
                            .is_none_or(|v| v != label.as_str())
                        || headers
                            .get(header::COOKIE)
                            .is_none_or(|v| v != session.as_str())
                    {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    calls.lock().push(body);
                    Json(grants.lock().clone()).into_response()
                },
            ),
        )
        .route(
            "/v1/access/users/:user",
            axum::routing::put(|| async { StatusCode::NO_CONTENT }),
        );
    let server = axum::Server::from_tcp(listener)
        .unwrap()
        .serve(worker.into_make_service());
    let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        server.await.unwrap();
    }));
    (stub, task)
}

#[tokio::test]
async fn member_picker_lists_cold_grants_and_owned_work_without_starting_workers() {
    use refact_lsp::event_bus_core::grant_store::GrantStore;
    use refact_runtime_api::{caller::AccountId, resource_access::Grant};

    let (dir, state, stopped) = fixture().await;
    let (_admin, member, account) = accounts(&state, &stopped);
    let root = |name| dir.path().join(name);
    let (stopped, owned_chat, owned_task, private, ambiguous, corrupt) = {
        let mut registry = state.projects.write().await;
        let stopped = registry
            .set_automation_suspended(&stopped, true)
            .await
            .unwrap()
            .unwrap();
        let mut extra = Vec::new();
        for name in [
            "owned-chat",
            "owned-task",
            "private",
            "ambiguous",
            "corrupt",
        ] {
            let path = root(name);
            std::fs::create_dir(&path).unwrap();
            extra.push(registry.open(path).await.unwrap());
        }
        let [owned_chat, owned_task, private, ambiguous, corrupt] =
            <[_; 5]>::try_from(extra).ok().unwrap();
        (stopped, owned_chat, owned_task, private, ambiguous, corrupt)
    };
    state.supervisor.set_automation_suspended(&stopped.id, true);
    let id = AccountId::new(account.as_str()).unwrap();
    let stopped_store = GrantStore::new(&stopped.root).unwrap();
    stopped_store
        .replace(
            &id,
            Some(Grant::Selected {
                keys: BTreeSet::new(),
            }),
        )
        .unwrap();
    let save = |path: &Path, owner: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            json!({
                "id": "my-chat", "root_chat_id": "my-chat", "created_by": owner,
                "title": "Chat", "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z", "model": "fixture",
                "mode": "agent", "tool_use": "agent", "messages": []
            })
            .to_string(),
        )
        .unwrap();
    };
    let saved_chat = owned_chat
        .root
        .join(".refact/trajectories/my-chat/my-chat.json");
    save(&saved_chat, &account);
    save(
        &ambiguous.root.join(".refact/trajectories/my-chat.json"),
        &account,
    );
    save(
        &ambiguous
            .root
            .join(".refact/trajectories/duplicate/my-chat.json"),
        "ffffffffffffffffffffffffffffffff",
    );
    let meta = owned_task.root.join(".refact/tasks/my-task/meta.yaml");
    std::fs::create_dir_all(meta.parent().unwrap()).unwrap();
    std::fs::write(
        meta,
        format!(
            "id: my-task\nname: Owned\nstatus: planning\ncreated_at: fixture\nupdated_at: fixture\nis_name_generated: false\ncreated_by: '{account}'\n"
        ),
    )
    .unwrap();
    std::fs::create_dir(corrupt.root.join(".refact")).unwrap();
    std::fs::write(corrupt.root.join(".refact/access.json"), "{invalid").unwrap();

    // Fence real spawning even when the implementation regresses; a picker must not wait on it.
    let _installation = state.supervisor.installation_drained().await.unwrap();
    let router = make_router(state.clone(), 8488);
    let picker = || async {
        let response = timeout(
            Duration::from_secs(5),
            router
                .clone()
                .oneshot(remote("/picker", "GET", Body::empty(), Some(&member), None)),
        )
        .await
        .expect("picker does not wait for startup")
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };
    let href =
        |project: &super::super::projects::ProjectEntry| format!("href=\"/p/{}/\"", project.id);
    let html = picker().await;
    for entry in [&stopped, &owned_chat, &owned_task] {
        assert!(html.contains(&href(entry)), "missing {}", entry.slug);
        assert!(!html.contains(&entry.root.to_string_lossy().to_string()));
    }
    for entry in [&private, &ambiguous, &corrupt] {
        assert!(!html.contains(&entry.slug), "leaked {}", entry.slug);
    }
    assert!(html.contains("Some projects could not be checked."));
    assert!(!private.root.join(".refact").exists());
    assert!(state.supervisor.worker_infos().await.is_empty());

    let alias = dir.path().join("linked-chat.json");
    std::fs::hard_link(&saved_chat, &alias).unwrap();
    assert!(!picker().await.contains(&href(&owned_chat)));
    std::fs::remove_file(saved_chat).unwrap();
    stopped_store.replace(&id, None).unwrap();
    let html = picker().await;
    assert!(!html.contains(&href(&stopped)));
    assert!(!html.contains(&href(&owned_chat)));
    assert!(html.contains(&href(&owned_task)));
    assert!(state.supervisor.worker_infos().await.is_empty());
}

#[tokio::test]
async fn only_own_projections_and_batched_item_grants_are_admitted() {
    crate::install_runtimes();
    let (_dir, state, project) = fixture().await;
    let (admin, member, account) = accounts(&state, &project);
    let (worker, _server) = worker(&state, &project, &account, &member).await;
    let router = make_router(state.clone(), 8488);
    let path = format!("/p/{project}/v1/event-bus");
    let control = format!("{path}/control");
    let (mut feed, id) = open(&router, &path, &member).await;
    let scoped = [
        Topic::HistoryList,
        Topic::ChatActivity,
        Topic::Notifications,
        Topic::AgentsStatus,
        Topic::TasksList,
        Topic::WorkspaceFiles,
        Topic::WorkspaceGit,
        Topic::CodeintelStatus,
        Topic::AppsCatalog,
    ];
    let own = |topic| key(topic, &project, None, Some(&account));
    let mut keys: Vec<_> = scoped.into_iter().map(own).collect();
    let chat = key(Topic::ChatThread, &project, Some("granted"), None);
    let task = key(Topic::TaskGoal, &project, None, Some("task"));
    keys.extend([
        chat.clone(),
        task.clone(),
        key(
            Topic::AgentsStatus,
            &project,
            Some("granted"),
            Some(&account),
        ),
    ]);
    let body = json!({"connection_id":id,"request_id":1,"replace":keys,"reset":[chat,task]});
    worker.calls.lock().clear();
    let mut request = remote(
        &control,
        "POST",
        Body::from(body.to_string()),
        Some(&member),
        Some(ORIGIN),
    );
    request.headers_mut().insert(
        "x-refact-multiuser-caller",
        HeaderValue::from_static("owner"),
    );
    assert_eq!(
        router.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        *worker.calls.lock(),
        [json!({"chatIds":["granted"],"taskIds":["task"]})]
    );
    assert_eq!(
        feed.record().await,
        notice(ControlRecord::SubscriptionAck(SubscriptionAck {
            request_id: 1,
            subscription_revision: 1
        }))
    );
    assert_eq!(
        state.event_bus.hub.current_keys(&id),
        keys.into_iter().collect()
    );
    for topic in scoped {
        for resource in [None, Some("another-account")] {
            denied(
                &router,
                &control,
                &member,
                &mut feed,
                &id,
                &key(topic, &project, None, resource),
            )
            .await;
        }
    }
    for key in [
        key(
            Topic::AgentsStatus,
            &project,
            Some("denied"),
            Some(&account),
        ),
        key(Topic::PythonWorkspace, &project, Some("denied"), None),
        key(Topic::JobsStatus, &project, Some("denied"), Some("granted")),
        key(Topic::TaskBoard, &project, None, Some("granted")),
        worker_key(Topic::WorkerHealth, &project),
        worker_key(Topic::AppsViews, &project),
        worker_key(Topic::BrowserStatus, &project),
        key(Topic::BrowserFrame, &project, None, Some("tab-a")),
        worker_key(Topic::WorkspaceRoots, "different"),
        local_key(Topic::DaemonLogs),
    ] {
        denied(&router, &control, &member, &mut feed, &id, &key).await;
    }
    let (mut admin_feed, admin_id) = open(&router, &path, &admin).await;
    let shared = json!({
        "connection_id": admin_id, "request_id": 1,
        "replace": [
            worker_key(Topic::HistoryList, &project),
            worker_key(Topic::WorkerHealth, &project),
            worker_key(Topic::BrowserStatus, &project),
            key(Topic::BrowserFrame, &project, None, Some("tab-a")),
        ]
    });
    assert_eq!(
        send(&router, &control, &admin, shared).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        admin_feed.record().await,
        notice(ControlRecord::SubscriptionAck(SubscriptionAck {
            request_id: 1,
            subscription_revision: 1
        }))
    );
    for key in [
        own(Topic::HistoryList),
        own(Topic::AppsCatalog),
        key(Topic::BrowserSelection, &project, None, Some("granted")),
    ] {
        denied(&router, &control, &admin, &mut admin_feed, &admin_id, &key).await;
    }
    let edit = json!({"connection_id":id,"request_id":3,"replace":[]});
    let second = state.accounts.sign_in("member", "fixture-member").unwrap();
    let second = format!("refact_session={}", second.token().as_str());
    for stranger in [&second, &admin] {
        assert_eq!(
            send(&router, &control, stranger, edit.clone())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert!(state.event_bus.hub.current_keys(&id).contains(&chat));
}

#[tokio::test]
async fn proxy_grant_loss_retires_only_denied_keys_until_project_access_is_lost() {
    let (_dir, state, project) = fixture().await;
    let (admin, member, account) = accounts(&state, &project);
    let (worker, _server) = worker(&state, &project, &account, &member).await;
    let router = make_router(state.clone(), 8488);
    let path = format!("/p/{project}/v1/event-bus");
    let control = format!("{path}/control");
    let chat = key(Topic::ChatThread, &project, Some("granted"), None);
    let task = key(Topic::TaskBoard, &project, None, Some("task"));
    let hub = &state.event_bus.hub;
    let (mut feed, id) = open(&router, &path, &member).await;
    let (mut peer, peer_id) = open(&router, &path, &admin).await;
    for (cookie, connection, stream) in [(&member, &id, &mut feed), (&admin, &peer_id, &mut peer)] {
        let body = json!({"connection_id":connection,"request_id":1,"replace":[chat,task]});
        assert_eq!(
            send(&router, &control, cookie, body).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            stream.record().await,
            notice(ControlRecord::SubscriptionAck(SubscriptionAck {
                request_id: 1,
                subscription_revision: 1
            }))
        );
    }
    let publish = |key: &TopicKey, value: &str| {
        hub.replace(Partition::Project, key.clone(), &json!({"value":value}))
            .unwrap();
        hub.finish_remote_checkpoint(&Partition::Project, key);
    };
    publish(&chat, "before");
    assert!(
        matches!(feed.record().await, WireRecord::Data(data) if data.scope == chat.scope && data.payload == json!({"value":"before"}))
    );
    *worker.grants.lock() = json!({"project":true,"chats":[],"tasks":["task"]});
    publish(&chat, "private");
    let mutation = remote(
        &format!("/p/{project}/v1/access/users/{account}"),
        "PUT",
        Body::from("{}"),
        Some(&admin),
        Some(ORIGIN),
    );
    let previous = *state.event_bus.access.borrow();
    let mut demand = hub.interest_changes();
    assert!(hub.current_keys(&id).contains(&chat));
    assert_eq!(
        router.clone().oneshot(mutation).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_ne!(previous, *state.event_bus.access.borrow());
    // Do not poll the response body until the subscription has actually been dropped.
    timeout(Duration::from_secs(5), async {
        while hub.current_keys(&id).contains(&chat) {
            demand.changed().await.unwrap();
        }
    })
    .await
    .expect("backpressured subscription revoked");
    assert_eq!(
        feed.record().await,
        problem(&chat, ErrorCode::Revoked, None)
    );
    assert_eq!(hub.current_keys(&id), BTreeSet::from([task.clone()]));
    assert!(
        matches!(peer.record().await, WireRecord::Data(data) if data.scope == chat.scope && data.payload == json!({"value":"private"}))
    );
    let reset = json!({"connection_id":id,"request_id":2,"reset":[chat]});
    assert_eq!(
        send(&router, &control, &member, reset).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        feed.record().await,
        problem(&chat, ErrorCode::Unauthorized, Some(2))
    );
    publish(&task, "retained");
    assert!(
        matches!(feed.record().await, WireRecord::Data(data) if data.scope == task.scope && data.payload == json!({"value":"retained"}))
    );
    assert!(
        matches!(peer.record().await, WireRecord::Data(data) if data.scope == task.scope && data.payload == json!({"value":"retained"}))
    );
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 2);
    let (mut idle, idle_id) = open(&router, &path, &member).await;
    let principal = member_principal(&state, &project, &member);
    assert!(hub.owns_connection(&principal, &id));
    assert!(hub.owns_connection(&principal, &idle_id));
    assert!(hub.current_keys(&idle_id).is_empty());
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 3);
    let mut demand = hub.interest_changes();
    publish(&task, "after project loss");
    *worker.grants.lock() = json!({"project":false,"chats":[],"tasks":["task"]});
    state.event_bus.access_changed();
    timeout(Duration::from_secs(5), async {
        while hub.owns_connection(&principal, &id) || hub.owns_connection(&principal, &idle_id) {
            demand.changed().await.unwrap();
        }
    })
    .await
    .expect("project denial retires both member streams without polling either body");
    assert!(hub.current_keys(&id).is_empty());
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 1);
    assert_revoked(&mut feed).await;
    assert_revoked(&mut idle).await;
    drop((feed, idle));
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 1);
    assert!(hub.current_keys(&peer_id).contains(&task));
    assert!(
        matches!(peer.record().await, WireRecord::Data(data) if data.scope == task.scope && data.payload == json!({"value":"after project loss"}))
    );
    drop(peer);
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 0);
}

#[tokio::test]
async fn logout_releases_proxy_lease_with_active_keys_before_polling() {
    let (_dir, state, project) = fixture().await;
    let (_admin, member, account) = accounts(&state, &project);
    let (_worker, _server) = worker(&state, &project, &account, &member).await;
    let router = make_router(state.clone(), 8488);
    let path = format!("/p/{project}/v1/event-bus");
    let (mut feed, id) = open(&router, &path, &member).await;
    let chat = key(Topic::ChatThread, &project, Some("granted"), None);
    let request = json!({"connection_id":id,"request_id":1,"replace":[chat]});
    assert_eq!(
        send(&router, &format!("{path}/control"), &member, request)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        feed.record().await,
        notice(ControlRecord::SubscriptionAck(SubscriptionAck {
            request_id: 1,
            subscription_revision: 1
        }))
    );
    let principal = member_principal(&state, &project, &member);
    let hub = &state.event_bus.hub;
    assert!(hub.owns_connection(&principal, &id));
    assert!(hub.current_keys(&id).contains(&chat));
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 1);
    let mut demand = hub.interest_changes();
    assert_eq!(
        send(&router, "/v1/auth/logout", &member, json!({}))
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    // Keep the response held and unpolled until the logout monitor retires it.
    timeout(Duration::from_secs(5), async {
        while hub.owns_connection(&principal, &id) {
            demand.changed().await.unwrap();
        }
    })
    .await
    .expect("logout retired the backpressured member");
    assert!(hub.current_keys(&id).is_empty());
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 0);
    assert_revoked(&mut feed).await;
}

#[tokio::test]
async fn access_monitor_releases_demand_without_restarting_a_stopped_worker() {
    let (_dir, state, project) = fixture().await;
    let (_admin, member, account) = accounts(&state, &project);
    let (_worker, _server) = worker(&state, &project, &account, &member).await;
    let router = make_router(state.clone(), 8488);
    let path = format!("/p/{project}/v1/event-bus");
    let (mut feed, id) = open(&router, &path, &member).await;
    let chat = key(Topic::ChatThread, &project, Some("granted"), None);
    let request = json!({"connection_id":id,"request_id":1,"replace":[chat]});
    assert_eq!(
        send(&router, &format!("{path}/control"), &member, request)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        feed.record().await,
        notice(ControlRecord::SubscriptionAck(SubscriptionAck {
            request_id: 1,
            subscription_revision: 1,
        }))
    );
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 1);
    let hub = &state.event_bus.hub;
    let mut demand = hub.interest_changes();
    assert!(hub.current_keys(&id).contains(&chat));
    state
        .supervisor
        .stop_worker(&project)
        .await
        .unwrap()
        .unwrap();
    let stopped = state.supervisor.worker_info(&project).await.unwrap();
    assert_eq!(
        stopped.state,
        crate::daemon::supervisor::WorkerState::Stopped
    );
    let _installation = state.supervisor.installation_drained().await.unwrap();
    state.event_bus.access_changed();
    timeout(Duration::from_secs(5), async {
        while hub.current_keys(&id).contains(&chat) {
            demand.changed().await.unwrap();
        }
    })
    .await
    .expect("monitor does not wait for startup");
    assert_eq!(state.supervisor.worker_info(&project).await, Some(stopped));
    assert_eq!(state.proxy_activity(&project).await.live_proxy_streams, 0);
    assert_eq!(
        feed.record().await,
        notice(ControlRecord::Closing(Closing {
            code: ErrorCode::Unavailable,
        }))
    );
}

#[tokio::test]
async fn grant_cut_discards_in_flight_user_lists_without_replacing_shared_activity() {
    use refact_lsp::event_bus::hub::Principal;
    let (_dir, state, project) = fixture().await;
    let bus = &state.event_bus;
    let access = bus.access.subscribe();
    let cut = *access.borrow();
    let own = key(Topic::ChatActivity, &project, None, Some("member"));
    let shared = worker_key(Topic::ChatActivity, &project);
    let principal = Principal::new("fixture".into());
    let connection = bus
        .hub
        .open(principal.clone(), bus.identity(Some(project.clone())))
        .unwrap();
    let request = serde_json::from_value(
        json!({"connection_id":connection.id(),"request_id":1,"replace":[own,shared]}),
    )
    .unwrap();
    bus.hub
        .commit(&principal, request, |_| Ok(Partition::Project))
        .unwrap();
    let mut link = Link {
        hub: &bus.hub,
        guard: &parking_lot::Mutex::new(()),
        cancel: &CancellationToken::new(),
        project: &project,
        managed_chats: &bus.managed_chats,
        updates: &bus.updates,
        revision: 1,
        applied: BTreeSet::from([own.clone(), shared.clone()]),
        rejected: BTreeMap::new(),
        reset: BTreeSet::new(),
        checkpoints_in_flight: BTreeSet::new(),
        overflowed: BTreeMap::new(),
    };
    let snapshot = |key: &TopicKey, seq, id| {
        WireRecord::Data(DataEnvelope {
            v: VERSION,
            topic: key.topic,
            scope: key.scope.clone(),
            epoch: "fixture".into(),
            seq: Seq(seq),
            subscription_revision: 1,
            data_type: DataType::Snapshot,
            payload: json!({"chats":[{"id":id,"title":"test","updated_at_ms":0,"session_state":"active","schedule_count":0,"paused_schedule_count":0}]}),
        })
    };
    link.apply_current(snapshot(&shared, 1, "shared"), &access, cut)
        .unwrap();
    link.apply_current(snapshot(&own, 1, "own"), &access, cut)
        .unwrap();
    assert_eq!(bus.managed_chats.read()[&project][0].id, "shared");
    let cursor = |key| bus.hub.cursor(&Partition::Project, key).map(|c| c.seq);
    assert_eq!(cursor(&own), Some(Seq(1)));
    bus.access_changed();
    assert_eq!(cursor(&own), None);
    link.apply_current(snapshot(&own, 2, "stale"), &access, cut)
        .unwrap();
    assert_eq!(cursor(&own), None);
    link.apply_current(snapshot(&shared, 2, "new"), &access, cut)
        .unwrap();
    assert_eq!(cursor(&shared), Some(Seq(2)));
    let updated = *access.borrow();
    link.apply_current(snapshot(&own, 3, "current"), &access, updated)
        .unwrap();
    assert_eq!(cursor(&own), Some(Seq(3)));
    assert_eq!(bus.managed_chats.read()[&project][0].id, "new");
}

#[tokio::test]
async fn an_identical_control_cannot_replay_its_cached_ack_after_access_is_lost() {
    use refact_auth_core::ProjectId;
    use refact_lsp::event_bus::hub::Principal;
    let (_dir, state, project) = fixture().await;
    let (_, member, account) = accounts(&state, &project);
    let (worker, _server) = worker(&state, &project, &account, &member).await;
    let router = make_router(state.clone(), 8488);
    let path = format!("/p/{project}/v1/event-bus/control");
    let request = remote(&path, "POST", Body::empty(), Some(&member), Some(ORIGIN));
    let identity = RequestIdentity::for_test(
        state.accounts.clone(),
        state.daemon_dir.join("project"),
        ProjectId::parse(&project).unwrap(),
        false,
        member.strip_prefix("refact_session="),
    );
    let access = BusAccess {
        route_project: Some(project.clone()),
        principal: Principal::new(identity.principal_id()),
    };
    let client = access::Client::bind(access, identity, request.headers()).unwrap();
    let hub = &state.event_bus.hub;
    // No stream monitor: the control path itself must retire a formerly approved key.
    let mut connection = hub
        .open(
            client.route.principal,
            state.event_bus.identity(Some(project.clone())),
        )
        .unwrap();
    let chat = key(Topic::ChatThread, &project, Some("granted"), None);
    let body = json!({"connection_id":connection.id(), "request_id":1, "replace":[chat]});
    assert_eq!(
        send(&router, &path, &member, body.clone()).await.status(),
        StatusCode::OK
    );
    assert!(hub.current_keys(connection.id()).contains(&chat));
    *worker.grants.lock() = json!({"project":true,"chats":[],"tasks":[]});
    assert_eq!(
        send(&router, &path, &member, body).await.status(),
        StatusCode::FORBIDDEN
    );
    assert!(hub.current_keys(connection.id()).is_empty());
    timeout(Duration::from_secs(2), async {
        assert!(matches!(
            connection.next().await,
            Some(WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Hello(_),
                ..
            }))
        ));
        assert_eq!(
            connection.next().await,
            Some(notice(ControlRecord::SubscriptionAck(SubscriptionAck {
                request_id: 1,
                subscription_revision: 1
            })))
        );
        assert_eq!(
            connection.next().await,
            Some(problem(&chat, ErrorCode::Unauthorized, Some(1)))
        );
        assert_eq!(
            connection.next().await,
            Some(problem(&chat, ErrorCode::Revoked, None))
        );
    })
    .await
    .unwrap();
}
