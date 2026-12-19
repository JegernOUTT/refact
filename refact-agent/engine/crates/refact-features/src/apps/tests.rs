use refact_runtime_api::event_bus::{
    ControlEnvelope, ControlRecord, ControlRequest, Interest, TopicKey, WireRecord,
};
use crate::event_bus;
use crate::event_bus_core::hub::{Connection, Partition, Principal};

pub(crate) async fn subscribe(app: &crate::app_state::AppState, keys: Vec<TopicKey>) -> Connection {
    let principal = Principal::new("apps-tests".into());
    let mut conn = app
        .gcx
        .event_bus
        .open(principal.clone(), crate::event_bus_core::identity(&app.gcx))
        .unwrap();
    let WireRecord::Control(ControlEnvelope {
        record: ControlRecord::Hello(hello),
        ..
    }) = conn.next().await.unwrap()
    else {
        panic!("hello first")
    };
    app.gcx
        .event_bus
        .commit_with_fresh_snapshots(
            &principal,
            ControlRequest {
                connection_id: hello.connection_id,
                request_id: 1,
                replace: Some(
                    keys.into_iter()
                        .map(|key| Interest {
                            topic: key.topic,
                            scope: key.scope,
                            cursor: None,
                            credits: None,
                        })
                        .collect(),
                ),
                reset: None,
            },
            |key| {
                refact_lsp::event_bus::validate_project_key(
                    key,
                    crate::event_bus_core::project_id(&app.gcx),
                )
                .map(|_| Partition::Project)
            },
            |_| true,
        )
        .unwrap();
    conn
}

// Its users drive a running app runtime, which only Unix starts.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) async fn subscribe_view(
    app: &crate::app_state::AppState,
    chat_id: Option<&str>,
    app_id: uuid::Uuid,
    binding: Option<uuid::Uuid>,
) -> (Connection, uuid::Uuid, TopicKey) {
    let view_id = uuid::Uuid::new_v4();
    let key = event_bus::apps_topics::view_key(&app.gcx, chat_id, view_id, app_id, binding);
    (subscribe(app, vec![key.clone()]).await, view_id, key)
}

use super::*;
use serde_json::json;

#[cfg(not(unix))]
#[tokio::test]
async fn runtime_refuses_process_sources_without_private_automation_permissions() {
    let project = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let runtimes = AppRuntimes::default();
    let error = match runtimes.get(project.path().to_path_buf(), gcx).await {
        Ok(_) => panic!("app runtime must not start without private automation permissions"),
        Err(error) => error,
    };
    assert_eq!(error, "private automation runtime permissions unsupported");
    assert!(runtimes.projects.lock().await.is_empty());
}

/// Where the app runtime cannot start, the catalog producer publishes no snapshot
/// (`event_bus::apps_topics`, `Projection::Unavailable` on a runtime error): the Apps catalog
/// topic reads as unavailable instead of listing apps.
#[cfg(not(unix))]
#[tokio::test]
async fn apps_bus_catalog_is_unavailable_without_private_automation_permissions() {
    use refact_runtime_api::event_bus::Topic;

    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    assert_eq!(
        runtime(&app, &Caller::Host).await.err().as_deref(),
        Some("private automation runtime permissions unsupported")
    );
    event_bus::apps_topics::start(&app.gcx);
    let catalog = crate::event_bus_core::project_key(&app.gcx, Topic::AppsCatalog);
    let mut catalog_stream = subscribe(&app, vec![catalog]).await;
    next_apps_snapshot(
        "unavailable catalog",
        &mut catalog_stream,
        Topic::AppsCatalog,
        |p| p == &json!({"code": "unavailable"}),
    )
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn worker_http_accepts_large_state_without_weakening_view_token_or_cas() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let created = execute(
        &app,
        Caller::Host,
        Command::Create {
            slug: "large-http".into(),
            name: "Large HTTP".into(),
        },
    )
    .await
    .unwrap();
    let id = serde_json::from_value(created["manifest"]["app_id"].clone()).unwrap();
    execute(
        &app,
        Caller::Host,
        Command::Publish {
            app_id: id,
            expected_revision: created["revision"].as_str().unwrap().into(),
        },
    )
    .await
    .unwrap();
    let (_stream, view_id, _) = subscribe_view(&app, None, id, None).await;
    let view = execute(
        &app,
        Caller::Host,
        Command::ViewRegister {
            view_id,
            app_id: id,
            chat_id: None,
            binding_id: None,
        },
    )
    .await
    .unwrap();
    let value = json!({"history": "metric-42;".repeat(2 * 1024 * 1024)});
    let command = json!({
        "action": "state_set", "app_id": id, "scope": {"type": "standalone"},
        "view_id": view["view_id"], "view_token": view["view_token"],
        "expected_revision": 0, "value": value,
    });
    let bytes = serde_json::to_vec(&command).unwrap();
    assert!(bytes.len() > 15 * 1024 * 1024);
    let router = refact_lsp::http::routers::make_refact_http_server(app.clone());
    let request = |bytes: Vec<u8>, origin: &str| {
        Request::builder()
            .method("POST")
            .uri("/v1/apps/commands")
            .header("content-type", "application/json")
            .header("host", "localhost:8001")
            .header("origin", origin)
            .body(Body::from(bytes))
            .unwrap()
    };
    let response = router
        .clone()
        .oneshot(request(bytes.clone(), "http://localhost:8001"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: serde_json::Value =
        serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
            .unwrap();
    assert_eq!(result, json!({"revision": 1, "value": value}));

    let conflict = router
        .clone()
        .oneshot(request(bytes, "http://localhost:8001"))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let mut wrong_view = command;
    wrong_view["expected_revision"] = json!(1);
    wrong_view["view_token"] = json!("wrong");
    let denied = router
        .oneshot(request(
            serde_json::to_vec(&wrong_view).unwrap(),
            "http://localhost:8001",
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
    let saved = runtime(&app, &Caller::Host)
        .await
        .unwrap()
        .store
        .read_state("large-http", refact_apps_core::StateScope::Standalone)
        .await
        .unwrap();
    assert_eq!(saved.revision, 1);
    assert_eq!(saved.value, value);
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_refuses_new_runtime_admission() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let host = crate::apps::runtimes(&gcx)
        .get(first.path().into(), gcx.clone())
        .await
        .unwrap();
    gcx.shutdown_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    crate::apps::runtimes(&gcx).shutdown().await;
    let result = crate::apps::runtimes(&gcx)
        .get(second.path().into(), gcx.clone())
        .await;
    let refused = matches!(&result, Err(error) if error.contains("shut"));
    crate::apps::runtimes(&gcx).shutdown().await;
    drop(host);
    assert!(refused, "registry admitted a runtime after shutdown");
}

#[tokio::test]
async fn member_apps_only_project_active_ui_and_never_draft_or_host_data() {
    let root = tempfile::tempdir().unwrap();
    let store = AppStore::open(root.path()).await.unwrap();
    let mut draft = store.create("board", "Board").await.unwrap();
    let id = draft.manifest.app_id;
    let unpublished = store.create("other", "Private").await.unwrap();
    assert!(
        published_ui(&store, unpublished.manifest.app_id, &unpublished.revision)
            .await
            .is_err()
    );
    let manifest = json!({
        "schema_version": 1, "app_id": id, "name": "Published", "icon": "sources/private.svg",
        "permissions": [{"type": "chat_read"}],
        "sources": [{"source_id": "private", "channel": "data", "driver": {"type":"manual"}}],
        "actions": [{"action_id": "private", "channel": "data"}]
    });
    for (file, content) in [
        (
            "sources/private.svg",
            r#"<svg viewBox="0 0 24 24"><circle cx="4" cy="4" r="2"/></svg>"#.into(),
        ),
        ("app.json", manifest.to_string()),
        ("sources/private.js", "privateSource()".into()),
        ("ui/app.js", "renderBoard()".into()),
        (
            "ui/index.html",
            r#"<script src="app.js"></script><script src="../sources/private.js"></script>"#.into(),
        ),
    ] {
        draft = store
            .write_file("board", file, content.into_bytes(), &draft.revision)
            .await
            .unwrap();
    }
    let active = store.publish("board", &draft.revision).await.unwrap();
    let mut changed = manifest;
    changed["name"] = json!("Draft name");
    let next = store
        .write_file(
            "board",
            "app.json",
            changed.to_string().into_bytes(),
            &active.revision,
        )
        .await
        .unwrap();
    let catalog = published_catalog(&store).await.unwrap();
    assert_eq!(catalog["diagnostics"], json!([]));
    assert_eq!(catalog["apps"].as_array().unwrap().len(), 1);
    let app = &catalog["apps"][0];
    assert_eq!(app["manifest"]["name"], "Published");
    assert_eq!(app["slug"], json!(id));
    assert!(app["manifest"]["icon"].is_null());
    assert!(app["icon_artwork"].is_null());
    assert_eq!(app["revision"], active.revision);
    for key in ["permissions", "sources", "actions"] {
        assert_eq!(app["manifest"][key], json!([]));
    }
    assert!(app.get("files").is_none());
    assert!(published_ui(&store, id, &next.revision).await.is_err());
    let ui = published_ui(&store, id, &active.revision).await.unwrap();
    assert!(ui.contains("renderBoard()"));
    assert!(!ui.contains("privateSource()"));
    store.publish("board", &next.revision).await.unwrap();
    assert!(published_ui(&store, id, &active.revision).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn published_document_and_view_state_use_immutable_bundle_and_exact_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let created = execute(
        &app,
        Caller::Host,
        Command::Create {
            slug: "demo".into(),
            name: "Demo".into(),
        },
    )
    .await
    .unwrap();
    let id = serde_json::from_value(created["manifest"]["app_id"].clone()).unwrap();
    execute(
        &app,
        Caller::Host,
        Command::Publish {
            app_id: id,
            expected_revision: created["revision"].as_str().unwrap().into(),
        },
    )
    .await
    .unwrap();
    execute(
        &app,
        Caller::Host,
        Command::WriteFile {
            app_id: id,
            path: "ui/index.html".into(),
            content: "draft only".into(),
            expected_revision: created["revision"].as_str().unwrap().into(),
        },
    )
    .await
    .unwrap();
    let doc = document(&app, id, None, None).await.unwrap();
    assert!(!doc["html"].as_str().unwrap().contains("draft only"));
    let (_stream, view_id, _) = subscribe_view(&app, None, id, None).await;
    let view = execute(
        &app,
        Caller::Host,
        Command::ViewRegister {
            view_id,
            app_id: id,
            chat_id: None,
            binding_id: None,
        },
    )
    .await
    .unwrap();
    let view_id = serde_json::from_value(view["view_id"].clone()).unwrap();
    let command = |token: String| Command::StateSet {
        app_id: id,
        scope: refact_apps_core::StateScope::Standalone,
        chat_id: None,
        view_id: Some(view_id),
        view_token: Some(token),
        expected_revision: 0,
        value: json!({"ok":true}),
    };
    assert!(execute(&app, Caller::Host, command("wrong".into()))
        .await
        .is_err());
    let state = execute(
        &app,
        Caller::Host,
        command(view["view_token"].as_str().unwrap().into()),
    )
    .await
    .unwrap();
    assert_eq!(state["revision"], 1);
    assert!(execute(
        &app,
        Caller::Host,
        command(view["view_token"].as_str().unwrap().into())
    )
    .await
    .unwrap_err()
    .contains("conflict"));
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn registered_worktree_uses_project_catalog_and_binding() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let source = source.canonicalize().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
    let (_root, _) = crate::caps::project_model_defaults_state(gcx.clone()).await;
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        "test/model".into(),
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: "test/model".into(),
                ..Default::default()
            },
            ..Default::default()
        }),
    );
    {
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let service = crate::worktrees::service::WorktreeService::new_async(
        app.gcx.cache_dir.clone(),
        source.clone(),
    )
    .await
    .unwrap();
    let old = service.load_registry().await.unwrap();
    let mut registry = old.clone();
    let checkout = service.worktree_path_for_id("test-wt").unwrap();
    std::fs::create_dir_all(&checkout).unwrap();
    let meta = crate::worktrees::types::WorktreeMeta {
        id: "test-wt".into(),
        kind: "chat".into(),
        root: checkout.clone(),
        source_workspace_root: source.clone(),
        repo_root: source.clone(),
        branch: None,
        base_branch: None,
        base_commit: None,
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: false,
    };
    registry
        .records
        .push(crate::worktrees::types::WorktreeRegistryRecord {
            creator_chat_id: None,
            meta: meta.clone(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            last_seen_at: None,
            references: vec![],
            last_known_status: None,
        });
    service
        .compare_and_save_registry(&old, &registry)
        .await
        .unwrap();
    let created = execute(
        &app,
        Caller::Host,
        Command::Create {
            slug: "shared".into(),
            name: "Shared".into(),
        },
    )
    .await
    .unwrap();
    let id: uuid::Uuid = serde_json::from_value(created["manifest"]["app_id"].clone()).unwrap();
    execute(
        &app,
        Caller::Host,
        Command::Publish {
            app_id: id,
            expected_revision: created["revision"].as_str().unwrap().into(),
        },
    )
    .await
    .unwrap();
    let binding = uuid::Uuid::new_v4();
    let mut session = crate::chat::types::ChatSession::new("worktree-chat".into());
    session.thread.model = "test/model".into();
    session.work_project_root = Some(source.clone());
    session.thread.worktree = Some(meta);
    session.thread.app_workspace = Some(serde_json::from_value(json!({"schema_version":1,"revision":1,"bindings":[{"binding_id":binding,"app_id":id}],"layout":{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"},{"kind":"app","binding_id":binding}],"active":0}})).unwrap());
    let session = Arc::new(Mutex::new(session));
    app.chat
        .sessions
        .write()
        .await
        .insert("worktree-chat".into(), session.clone());
    let host = runtime(&app, &Caller::Host).await.unwrap();
    let caller = Caller::HostChat {
        chat_id: "worktree-chat".into(),
    };
    let worktree = runtime(&app, &caller).await.unwrap();
    assert!(Arc::ptr_eq(&host, &worktree));
    assert_eq!(
        document(&app, id, Some("worktree-chat".into()), Some(binding))
            .await
            .unwrap()["app_id"],
        json!(id)
    );
    // Check process custody before AppsViews starts reading the owner session.
    // The adapter intentionally refuses to authorize while that session is busy.
    let process = app
        .gcx
        .exec_registry
        .register(
            crate::exec::ExecProcessMeta::new(crate::exec::ExecMode::Background, "test".into())
                .with_chat_id("worktree-chat")
                .with_workspace(checkout.clone()),
            1024,
        )
        .await;
    let process_def = refact_apps_core::SourceDefinition {
        source_id: "process".into(),
        channel: "logs".into(),
        driver: refact_apps_core::SourceDriver::Process {
            process_id: process.meta.process_id.to_string(),
            chat_id: Some("worktree-chat".into()),
        },
        permissions: vec![refact_apps_core::Permission::Process],
    };
    let app_id = id.to_string();
    host.automation
        .configure(
            &app_id,
            "process-revision".into(),
            vec![process_def.clone()],
        )
        .await
        .unwrap();
    let sync_process = || {
        host.process_sources.sync(
            &app_id,
            "process-revision",
            std::slice::from_ref(&process_def),
            "worktree-chat",
        )
    };
    {
        let _owner = session.lock().await;
        assert_eq!(
            sync_process().await.unwrap_err(),
            "process owner session busy"
        );
    }
    sync_process().await.unwrap();
    let registered = session.lock().await.thread.worktree.take().unwrap();
    // An already-bound process must still reject the same chat in another checkout.
    assert_eq!(
        sync_process().await.unwrap_err(),
        "process source owner or checkout mismatch"
    );
    session.lock().await.thread.worktree = Some(registered);
    sync_process().await.unwrap();

    event_bus::apps_topics::start(&app.gcx);
    let (mut stream, view_id, _) =
        subscribe_view(&app, Some("worktree-chat"), id, Some(binding)).await;
    use refact_runtime_api::event_bus::Topic;
    next_apps_snapshot("chat initial", &mut stream, Topic::AppsViews, |p| {
        p["views"] == json!([])
    })
    .await;
    let view = execute(
        &app,
        caller,
        Command::ViewRegister {
            view_id,
            app_id: id,
            chat_id: Some("worktree-chat".into()),
            binding_id: Some(binding),
        },
    )
    .await
    .unwrap();
    next_apps_snapshot("chat registration", &mut stream, Topic::AppsViews, |p| {
        p["views"][0]["view_id"] == json!(view_id) && p["views"][0]["binding_id"] == json!(binding)
    })
    .await;
    let view_id = serde_json::from_value(view["view_id"].clone()).unwrap();
    let set = || Command::StateSet {
        app_id: id,
        scope: refact_apps_core::StateScope::Binding {
            binding_id: binding,
        },
        chat_id: Some("worktree-chat".into()),
        view_id: Some(view_id),
        view_token: Some(view["view_token"].as_str().unwrap().into()),
        expected_revision: 0,
        value: json!({"shared": 7}),
    };
    assert_eq!(
        execute(&app, Caller::Host, set()).await.unwrap()["revision"],
        1
    );
    assert!(execute(&app, Caller::Host, set())
        .await
        .unwrap_err()
        .contains("conflict"));
    assert_eq!(
        document(&app, id, Some("worktree-chat".into()), Some(binding))
            .await
            .unwrap()["state"]["value"],
        json!({"shared": 7})
    );
    let details = execute(
        &app,
        Caller::Host,
        Command::Details {
            app_id: id,
        },
    )
    .await
    .unwrap();
    assert!(details["chats"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["chat_id"] == "worktree-chat" && v["binding_ids"] == json!([binding])));
    let listed = execute(
        &app,
        Caller::HostChat {
            chat_id: "worktree-chat".into(),
        },
        Command::List {},
    )
    .await
    .unwrap();
    assert!(listed["apps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["manifest"]["app_id"] == json!(id)));

    // A host-approved source and feed survive lookup through another checkout.
    let def = refact_apps_core::SourceDefinition {
        source_id: "input".into(),
        channel: "display".into(),
        driver: refact_apps_core::SourceDriver::Internal {
            topic: "metrics".into(),
        },
        permissions: vec![refact_apps_core::Permission::Internal {
            topic: "metrics".into(),
        }],
    };
    host.automation
        .configure(&id.to_string(), "test-revision".into(), vec![def])
        .await
        .unwrap();
    host.automation
        .set_grant(&id.to_string(), "input", true)
        .await
        .unwrap();
    host.automation
        .set_demand(&id.to_string(), "input", "test", true)
        .await
        .unwrap();
    host.automation
        .publish_internal("metrics", json!({"reading": 42}))
        .await
        .unwrap();
    let feed = execute(
        &app,
        Caller::HostChat {
            chat_id: "worktree-chat".into(),
        },
        Command::SourceRead {
            app_id: id,
            source_id: "input".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(feed["data"], json!({"reading":42}));
    assert_eq!(
        host.automation.snapshot(&id.to_string()).await[0].data,
        Some(json!({"reading":42}))
    );

    // The actual source-project app path, not the checkout-local path, controls model egress.
    let tool = Caller::Tool {
        chat_id: "worktree-chat".into(),
        model: Some("test/model".into()),
    };
    preflight_tool_records(&app, &tool).await.unwrap();
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        refact_privacy::PrivacyPolicy {
            zones: vec![refact_privacy::Zone {
                name: "private-app".into(),
                patterns: vec![format!("{}/**", source.join(".refact/apps").display())],
                send_to: vec!["other".into()],
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        execute(&app, tool, Command::List {}).await.is_err(),
        "private source project catalog reached model"
    );

    // A different open project cannot use this project's binding even with the exact UUIDs.
    let foreign = dir.path().join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    app.gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .push(foreign.clone());
    {
        let mut session = session.lock().await;
        session.thread.worktree = None;
        session.work_project_root = Some(foreign);
    }
    assert!(
        validate_binding(&app, &host, id, Some("worktree-chat"), Some(binding))
            .await
            .is_err()
    );
    {
        let mut session = session.lock().await;
        session.thread.worktree = Some(registry.records[0].meta.clone());
        session.work_project_root = Some(source.clone());
    }
    assert!(document(
        &app,
        id,
        Some("worktree-chat".into()),
        Some(uuid::Uuid::new_v4())
    )
    .await
    .is_err());
    {
        let mut guard = session.lock().await;
        let saved = guard.thread.app_workspace.clone();
        let detached = serde_json::from_value(json!({
            "schema_version":1,"revision":2,"bindings":[],
            "layout":{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"}],"active":0}
        }))
        .unwrap();
        crate::chat::app_workspace::apply_set_app_workspace_locked(&mut guard, 1, detached)
            .unwrap();
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                match stream
                    .next()
                    .await
                    .expect("revocation expected before stream closure")
                {
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::TopicError(error),
                        ..
                    }) if error.code == refact_runtime_api::event_bus::ErrorCode::Revoked => break,
                    _ => continue,
                }
            }
        })
        .await
        .expect("binding detach immediately revokes the view topic");
        assert!(host.views.lock().await.lookup(view_id).is_err());
        session.lock().await.thread.app_workspace = saved;
    }
    let mut removed = registry.clone();
    removed.records.clear();
    service
        .compare_and_save_registry(&registry, &removed)
        .await
        .unwrap();
    assert!(
        document(&app, id, Some("worktree-chat".into()), Some(binding))
            .await
            .is_err()
    );
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

async fn next_apps_snapshot(
    label: &str,
    conn: &mut Connection,
    expected: refact_runtime_api::event_bus::Topic,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    // A diagnostic bound, not a budget: with the other apps tests running in the process on a
    // loaded machine, even the first catalog snapshot took longer than the old 8 s. A bus that
    // never sends the frame still fails here, with the last frame it did send.
    const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(120);
    let mut last = None;
    let result = tokio::time::timeout(WATCHDOG, async {
        loop {
            let record = conn.next().await.expect("bus remains open");
            if let WireRecord::Data(frame) = record {
                if frame.topic == expected && predicate(&frame.payload) {
                    return frame.payload;
                }
                last = Some((frame.topic, frame.payload));
            }
        }
    })
    .await;
    result.unwrap_or_else(|_| {
        panic!("watchdog: no Apps bus snapshot {label} within {WATCHDOG:?}; last frame {last:?}")
    })
}

// Apps run on the private automation runtime, which only Unix provides: elsewhere
// `refact_scheduler_core::automation::journal::private_runtime_directory` refuses with "private
// automation runtime permissions unsupported" (its `#[cfg(not(unix))]` branch), so the app
// runtime never starts. `runtime_refuses_process_sources_without_private_automation_permissions`
// and `apps_bus_catalog_is_unavailable_without_private_automation_permissions` pin that.
#[cfg(unix)]
#[tokio::test]
async fn apps_bus_projects_catalog_store_mutation_and_stream_renewal_is_not_required() {
    use refact_runtime_api::event_bus::Topic;

    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    event_bus::apps_topics::start(&app.gcx);
    let catalog = crate::event_bus_core::project_key(&app.gcx, Topic::AppsCatalog);
    let generic = crate::event_bus_core::project_key(&app.gcx, Topic::AppsViews);
    let mut catalog_stream = subscribe(&app, vec![catalog]).await;
    let mut host = subscribe(&app, vec![generic]).await;
    let initial = next_apps_snapshot(
        "host catalog initial",
        &mut catalog_stream,
        Topic::AppsCatalog,
        |p| p["apps"] == json!([]),
    )
    .await;
    assert_eq!(initial["diagnostics"], json!([]));
    next_apps_snapshot("host views initial", &mut host, Topic::AppsViews, |p| {
        p["views"] == json!([])
    })
    .await;

    let runtime = runtime(&app, &Caller::Host).await.unwrap();
    let created = runtime
        .store
        .create("from-store", "From Store")
        .await
        .unwrap();
    let app_id = created.manifest.app_id;
    next_apps_snapshot(
        "catalog create notification",
        &mut catalog_stream,
        Topic::AppsCatalog,
        |p| p["apps"][0]["manifest"]["app_id"] == json!(app_id),
    )
    .await;
    let bundle = runtime
        .store
        .publish("from-store", &created.revision)
        .await
        .unwrap();
    next_apps_snapshot(
        "catalog publish notification",
        &mut catalog_stream,
        Topic::AppsCatalog,
        |p| p["apps"][0]["active_revision"] == json!(bundle.revision),
    )
    .await;

    let opened = execute(
        &app,
        Caller::Host,
        Command::Open {
            app_id,
            chat_id: None,
            binding_id: None,
        },
    )
    .await
    .unwrap();
    let delta = next_apps_snapshot("host open delta", &mut host, Topic::AppsViews, |p| {
        p["data"]["request_id"] == opened["request_id"]
    })
    .await;
    assert_eq!(delta["kind"], "view_request");
    assert_eq!(delta["data"]["method"], "open");
    let mut mounted_later = subscribe(
        &app,
        vec![crate::event_bus_core::project_key(
            &app.gcx,
            Topic::AppsViews,
        )],
    )
    .await;
    let fresh = next_apps_snapshot(
        "host remount checkpoint",
        &mut mounted_later,
        Topic::AppsViews,
        |_| true,
    )
    .await;
    assert_eq!(fresh["events"], json!([]));
    assert!(fresh.get("data").is_none());
    drop(mounted_later);

    let (mut view_conn, view_id, key) = subscribe_view(&app, None, app_id, None).await;
    next_apps_snapshot("view initial", &mut view_conn, Topic::AppsViews, |p| {
        p["views"] == json!([])
    })
    .await;
    let register = || {
        execute(
            &app,
            Caller::Host,
            Command::ViewRegister {
                view_id,
                app_id,
                chat_id: None,
                binding_id: None,
            },
        )
    };
    let receipt = register().await.unwrap();
    let view = next_apps_snapshot("view registration", &mut view_conn, Topic::AppsViews, |p| {
        p["views"][0]["view_id"] == json!(view_id)
    })
    .await;
    assert!(!view
        .to_string()
        .contains(receipt["view_token"].as_str().unwrap()));
    execute(
        &app,
        Caller::Host,
        Command::ViewPresence {
            view_id,
            view_token: receipt["view_token"].as_str().unwrap().into(),
            visible: Some(true),
            focused: None,
            ready: Some(true),
        },
    )
    .await
    .unwrap();
    next_apps_snapshot("view after ready", &mut view_conn, Topic::AppsViews, |p| {
        p["views"][0]["usable"] == true
    })
    .await;
    next_apps_snapshot("host views live", &mut host, Topic::AppsViews, |p| {
        p["views"][0]["view_id"] == json!(view_id)
    })
    .await;
    drop(view_conn);
    assert!(!app
        .gcx
        .event_bus
        .interests()
        .contains(&(Partition::Project, key)));
    assert!(runtime.views.lock().await.lookup(view_id).is_err());
    assert!(register().await.unwrap_err().contains("event bus interest"));
    next_apps_snapshot("host views released", &mut host, Topic::AppsViews, |p| {
        p["views"] == json!([])
    })
    .await;
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

// Needs the app runtime, which only Unix can start (see the catalog test above).
#[cfg(unix)]
#[tokio::test]
async fn apps_bus_retained_sources_follow_current_authorization() {
    use refact_runtime_api::event_bus::Topic;

    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let runtime = runtime(&app, &Caller::Host).await.unwrap();
    let mut created = runtime.store.create("fixture", "Fixture").await.unwrap();
    created
        .manifest
        .sources
        .push(refact_apps_core::SourceDefinition {
            source_id: "reading".into(),
            channel: "display".into(),
            driver: refact_apps_core::SourceDriver::Manual,
            permissions: vec![],
        });
    let draft = runtime
        .store
        .write_file(
            "fixture",
            "app.json",
            serde_json::to_vec(&created.manifest).unwrap(),
            &created.revision,
        )
        .await
        .unwrap();
    let id = draft.manifest.app_id;
    let app_id = id.to_string();
    execute(
        &app,
        Caller::Host,
        Command::Publish {
            app_id: id,
            expected_revision: draft.revision,
        },
    )
    .await
    .unwrap();

    let source = "reading";
    let automation = &runtime.automation;
    automation.set_grant(&app_id, source, true).await.unwrap();
    event_bus::apps_topics::start(&app.gcx);
    let (mut stream, view_id, _) = subscribe_view(&app, None, id, None).await;
    execute(
        &app,
        Caller::Host,
        Command::ViewRegister {
            view_id,
            app_id: id,
            chat_id: None,
            binding_id: None,
        },
    )
    .await
    .unwrap();
    next_apps_snapshot(
        "authorized view has demand",
        &mut stream,
        Topic::AppsViews,
        |frame| frame["sources"][0]["status"] == "running",
    )
    .await;

    let live = json!({"fixture_reading": 41});
    let fresh = json!({"fixture_reading": 42});
    let has_journal_value = |frame: &serde_json::Value, value: &serde_json::Value| {
        frame["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "source" && event["data"]["data"] == *value)
    };
    let contains_value = |frame: &serde_json::Value, value: &serde_json::Value| {
        (
            frame["sources"][0]["data"] == *value,
            has_journal_value(frame, value),
        )
    };
    automation
        .publish(&app_id, source, live.clone())
        .await
        .unwrap();
    next_apps_snapshot(
        "authorized observation",
        &mut stream,
        Topic::AppsViews,
        |frame| contains_value(frame, &live) == (true, true),
    )
    .await;

    // Markers are emitted only after the transition has returned. No timed
    // absence or scheduler timing assumptions in the negative assertions.
    let mark = |name| {
        runtime
            .events
            .emit("app_event", json!({"app_id": id, "fixture": name}));
        name
    };
    let marked = |name| {
        move |frame: &serde_json::Value| {
            frame["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["kind"] == "app_event" && event["data"]["fixture"] == name)
        }
    };

    automation.pause(&app_id, source, true).await.unwrap();
    let paused = next_apps_snapshot(
        "paused source",
        &mut stream,
        Topic::AppsViews,
        marked(mark("paused")),
    )
    .await;
    assert_eq!(
        contains_value(&paused, &live),
        (true, true),
        "pause is not revocation"
    );
    automation.pause(&app_id, source, false).await.unwrap();
    let consumer = format!("view:{view_id}");
    automation
        .set_demand(&app_id, source, &consumer, false)
        .await
        .unwrap();
    let idle = next_apps_snapshot(
        "idle source",
        &mut stream,
        Topic::AppsViews,
        marked(mark("idle")),
    )
    .await;
    assert_eq!(idle["sources"][0]["status"], "passive");
    assert_eq!(
        contains_value(&idle, &live),
        (true, true),
        "lost demand is not revocation"
    );
    automation
        .set_demand(&app_id, source, &consumer, true)
        .await
        .unwrap();

    automation.set_grant(&app_id, source, false).await.unwrap();
    let revoked = next_apps_snapshot(
        "revoked source",
        &mut stream,
        Topic::AppsViews,
        marked(mark("revoked")),
    )
    .await;
    assert_eq!(
        automation.snapshot(&app_id).await[0].data,
        Some(live.clone())
    );
    automation.set_grant(&app_id, source, true).await.unwrap();
    let regranted = next_apps_snapshot(
        "regranted without new data",
        &mut stream,
        Topic::AppsViews,
        marked(mark("regranted")),
    )
    .await;
    assert_eq!(
        (
            contains_value(&revoked, &live),
            contains_value(&regranted, &live)
        ),
        ((false, false), (false, false)),
        "revocation and regrant must not project old snapshot or journal data"
    );
    automation
        .publish(&app_id, source, fresh.clone())
        .await
        .unwrap();
    let current = next_apps_snapshot("new observation", &mut stream, Topic::AppsViews, |frame| {
        contains_value(frame, &fresh) == (true, true)
    })
    .await;
    assert_eq!(contains_value(&current, &live), (false, false));

    use refact_scheduler_core::sources::SourcePolicy;
    automation
        .set_policy(
            &app_id,
            source,
            SourcePolicy {
                stale_after_ms: 8_000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    automation.set_grant(&app_id, source, true).await.unwrap();
    let replaced = next_apps_snapshot(
        "replaced source policy",
        &mut stream,
        Topic::AppsViews,
        marked(mark("replaced")),
    )
    .await;
    assert_eq!(contains_value(&replaced, &fresh), (false, false));
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

/// A bound on every wait in the start tests below: a broken start fails them instead of hanging.
const WATCHDOG: std::time::Duration = std::time::Duration::from_secs(120);

/// `task`'s outcome, within the watchdog.
async fn joined<T>(task: tokio::task::JoinHandle<T>) -> Result<T, tokio::task::JoinError> {
    tokio::time::timeout(WATCHDOG, task)
        .await
        .expect("watchdog: the task never finished")
}

/// Opening an app runtime opens SQLite databases (the automation service's journal with its
/// fsync among them) on the blocking pool. On this single-threaded runtime the journal open waits
/// until another task has run, which it never could while the open blocked the only worker.
/// (Without Unix private runtime permissions the runtime does not start at all.)
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn app_runtime_opens_its_databases_off_the_async_worker() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let (entered, opening) = tokio::sync::oneshot::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let waited = std::sync::Arc::new(std::sync::Mutex::new(None));
    let _hook = refact_scheduler_core::sources::test_hooks::on_journal_open({
        let (root, waited) = (root.clone(), waited.clone());
        let entered = std::sync::Mutex::new(Some(entered));
        let released = std::sync::Mutex::new(released);
        move |opened| {
            if opened == root {
                if let Some(entered) = entered.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                let outcome = released.lock().unwrap().recv_timeout(WATCHDOG);
                *waited.lock().unwrap() = Some(outcome.is_ok());
            }
        }
    });
    // Releases the open once it has started: only possible while this worker is free.
    tokio::spawn(async move {
        if opening.await.is_ok() {
            let _ = release.send(());
        }
    });
    let runtime =
        tokio::time::timeout(WATCHDOG, crate::apps::runtimes(&gcx).get(root, gcx.clone()))
            .await
            .expect("watchdog: the app runtime never started");
    assert!(runtime.is_ok(), "{:?}", runtime.err());
    assert_eq!(
        *waited.lock().unwrap(),
        Some(true),
        "the automation journal opened on the async worker"
    );
    crate::apps::runtimes(&gcx).shutdown().await;
}

/// A caller cancelled during an app runtime's start leaves the start running: with nobody
/// waiting it publishes the runtime by itself, constructed once, and a retry gets that runtime.
/// The project has one automation service, one credential resolver installation (replacing it
/// would revoke credential-backed grants) and one generic runtime, whose authority validator stays
/// the published runtime's (a dropped one would pause project sources and write their grants off).
#[cfg(unix)]
#[tokio::test]
async fn a_cancelled_start_publishes_by_itself_and_keeps_grants_and_the_validator() {
    use refact_apps_core::{SourceDefinition, SourceDriver};
    use refact_scheduler_core::sources::{AutomationService, CredentialBinding, SourcePolicy};
    use start_hooks::Stage;

    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let runtimes = crate::apps::runtimes(&gcx);
    let stages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (entered, holding) = tokio::sync::oneshot::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let _hook = start_hooks::on_stage({
        let (root, stages) = (root.clone(), stages.clone());
        let entered = std::sync::Mutex::new(Some(entered));
        let released = std::sync::Mutex::new(released);
        move |at, stage| {
            if at != root {
                return;
            }
            stages.lock().unwrap().push(stage);
            // The first start waits inside the generic runtime's construction.
            if stage == Stage::GenericStarting {
                if let Some(entered) = entered.lock().unwrap().take() {
                    let _ = entered.send(());
                    let _ = released.lock().unwrap().recv_timeout(WATCHDOG);
                }
            }
        }
    });
    let first = {
        let (runtimes, root, gcx) = (runtimes.clone(), root.clone(), gcx.clone());
        tokio::spawn(async move { runtimes.get(root, gcx).await })
    };
    tokio::time::timeout(WATCHDOG, holding)
        .await
        .expect("watchdog: the start never reached the generic runtime")
        .unwrap();
    // Meanwhile another app's credential-backed source is granted in the project's automation
    // service, which the registry shares with the start.
    let service = AutomationService::new_suspended(&root).unwrap();
    service
        .configure(
            "probe-app",
            "r1".into(),
            vec![SourceDefinition {
                source_id: "secure".into(),
                channel: "values".into(),
                driver: SourceDriver::Sse {
                    url: "https://example.com/events".into(),
                },
                permissions: vec![],
            }],
        )
        .await
        .unwrap();
    service
        .set_policy(
            "probe-app",
            "secure",
            SourcePolicy {
                credential_bindings: vec![CredentialBinding {
                    reference: "fixture".into(),
                    header: "authorization".into(),
                    scheme: Some("Bearer".into()),
                    expected_identity_revision: Some("identity-1".into()),
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    service
        .set_grant("probe-app", "secure", true)
        .await
        .unwrap();
    drop(service);

    // The only caller goes away; the start goes on and publishes with nobody waiting for it.
    first.abort();
    assert!(matches!(joined(first).await, Err(error) if error.is_cancelled()));
    release.send(()).unwrap();
    drop(release);
    let published = tokio::time::timeout(WATCHDOG, async {
        loop {
            if let Some(runtime) = runtimes.projects.lock().await.running.get(&root).cloned() {
                return runtime;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watchdog: the start never published its runtime without a waiter");
    let constructed = [
        Stage::AutomationOpened,
        Stage::CredentialsInstalled,
        Stage::GenericStarting,
        Stage::GenericStarted,
    ];
    assert_eq!(
        *stages.lock().unwrap(),
        constructed,
        "the project's services were constructed more than once"
    );
    // A retry gets the published runtime and starts nothing.
    let again = tokio::time::timeout(WATCHDOG, runtimes.get(root.clone(), gcx.clone()))
        .await
        .expect("watchdog: the retry never got the runtime")
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&published, &again));
    assert_eq!(*stages.lock().unwrap(), constructed);
    // The validator answers for the published runtime: a dropped one is "unavailable".
    assert_eq!(
        published.automation.authority_for_test(
            crate::scheduler::generic_runtime::PROJECT_SOURCE_OWNER,
            "probe"
        ),
        Some(Err("source not compiled".to_string()))
    );
    let secure = published.automation.snapshot("probe-app").await;
    assert!(
        secure
            .iter()
            .any(|event| event.source_id == "secure" && event.view_stamp().is_some()),
        "the credential-backed grant was revoked: {secure:?}"
    );
    runtimes.shutdown().await;
}

/// A start that panics settles every caller and the shutdown waiting for it: each waiter gets the
/// panic, and a shutdown that polled while the panic was being settled is woken and finishes. (A
/// panic inside the shared outcome would poison it without waking such a poller, which would then
/// wait forever.)
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicking_start_settles_its_waiters_and_shutdown() {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Wake, Waker};

    use start_hooks::Stage;

    const TOKEN: &str = "app runtime start panics in a test (7f3c)";
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let runtimes = crate::apps::runtimes(&gcx);
    // The start panics inside the generic runtime's construction once the test lets it go on.
    let (entered, holding) = tokio::sync::oneshot::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let _hook = start_hooks::on_stage({
        let root = root.clone();
        let entered = Mutex::new(Some(entered));
        let released = Mutex::new(released);
        move |at, stage| {
            if at == root && stage == Stage::GenericStarting {
                if let Some(entered) = entered.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                let _ = released.lock().unwrap().recv_timeout(WATCHDOG);
                panic!("{TOKEN}");
            }
        }
    });
    let waiters: Vec<_> = (0..2)
        .map(|_| {
            let (runtimes, root, gcx) = (runtimes.clone(), root.clone(), gcx.clone());
            tokio::spawn(async move { runtimes.get(root, gcx).await.map(|_| ()) })
        })
        .collect();
    tokio::time::timeout(WATCHDOG, holding)
        .await
        .expect("watchdog: the start never reached the generic runtime")
        .unwrap();

    // A shutdown, polled by hand: it waits for the start in flight.
    struct Woken {
        flag: AtomicBool,
        notify: tokio::sync::Notify,
    }
    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.flag.store(true, Ordering::SeqCst);
            self.notify.notify_one();
        }
    }
    let woken = Arc::new(Woken {
        flag: AtomicBool::new(false),
        notify: tokio::sync::Notify::new(),
    });
    let shutdown: Arc<Mutex<Pin<Box<dyn Future<Output = ()> + Send>>>> =
        Arc::new(Mutex::new(Box::pin({
            let runtimes = runtimes.clone();
            async move { runtimes.shutdown().await }
        })));
    let poll_shutdown = {
        let (shutdown, waker) = (shutdown.clone(), Waker::from(woken.clone()));
        move || -> Poll<()> {
            shutdown
                .lock()
                .unwrap()
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
        }
    };
    assert!(
        poll_shutdown().is_pending(),
        "the shutdown did not wait for the start"
    );
    // The waiter that settles the panic lets the shutdown poll again first: it finds the outcome
    // being settled, and must be woken once it is.
    let settled = Arc::new(tokio::sync::Notify::new());
    crate::owned::test_hooks::on_settling_panic(TOKEN, {
        let (woken, poll_shutdown, settled) =
            (woken.clone(), poll_shutdown.clone(), settled.clone());
        move || {
            woken.flag.store(false, Ordering::SeqCst);
            assert!(poll_shutdown().is_pending());
            settled.notify_one();
        }
    });
    release.send(()).unwrap();
    tokio::time::timeout(WATCHDOG, settled.notified())
        .await
        .expect("watchdog: no waiter settled the panicked start");
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if woken.flag.swap(false, Ordering::SeqCst) && poll_shutdown().is_ready() {
                return;
            }
            woken.notify.notified().await;
        }
    })
    .await
    .expect("the shutdown waiting for the panicked start was never woken");
    for waiter in waiters {
        let error = joined(waiter)
            .await
            .expect_err("a waiter got a runtime from a start that panicked");
        let panic = error.into_panic();
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                panic
                    .downcast_ref::<&str>()
                    .map(|message| message.to_string())
            })
            .unwrap_or_default();
        assert!(message.contains(TOKEN), "{message}");
    }
    // The failed start left nothing behind: a new one may begin.
    assert!(runtimes.projects.lock().await.starting.is_empty());
}

/// A network source of a published app whose policy, as the host applied it, binds an enrolled
/// credential: the source `execute_tool_source_control` grants, through the app runtime's shared
/// source service.
#[cfg(unix)]
struct GrantedSource {
    _dir: tempfile::TempDir,
    app: crate::app_state::AppState,
    runtime: Arc<AppRuntime>,
    id: uuid::Uuid,
    /// The app's published revision, which the grant is asked for.
    revision: String,
    definition: refact_apps_core::SourceDefinition,
    policy: refact_scheduler_core::sources::SourcePolicy,
    store: crate::scheduler::credentials::AutomationCredentialStore,
    binding: refact_scheduler_core::sources::CredentialBinding,
}

#[cfg(unix)]
impl GrantedSource {
    const ORIGIN: &'static str = "https://example.com";
    const SOURCE: &'static str = "secure";
    const CHAT: &'static str = "grant-chat";
    const MODEL: &'static str = "test/model";

    /// The chat whose tool call asks for the grant.
    fn caller() -> Caller {
        Caller::Tool {
            chat_id: Self::CHAT.into(),
            model: Some(Self::MODEL.into()),
        }
    }

    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        // The tool caller's model, in the current catalog.
        let (_root, _) = crate::caps::project_model_defaults_state(gcx.clone()).await;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            Self::MODEL.into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: Self::MODEL.into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        crate::global_context::tests::install_stamped_caps(&gcx, Arc::new(caps), now).await;
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let runtime = runtime(&app, &Caller::Host).await.unwrap();
        let definition = refact_apps_core::SourceDefinition {
            source_id: Self::SOURCE.into(),
            channel: "values".into(),
            driver: refact_apps_core::SourceDriver::Sse {
                url: format!("{}/events", Self::ORIGIN),
            },
            permissions: vec![],
        };
        let mut created = runtime.store.create("fixture", "Fixture").await.unwrap();
        created.manifest.sources.push(definition.clone());
        let draft = runtime
            .store
            .write_file(
                "fixture",
                "app.json",
                serde_json::to_vec(&created.manifest).unwrap(),
                &created.revision,
            )
            .await
            .unwrap();
        let id = draft.manifest.app_id;
        execute(
            &app,
            Caller::Host,
            Command::Publish {
                app_id: id,
                expected_revision: draft.revision,
            },
        )
        .await
        .unwrap();
        let revision = runtime.store.published("fixture").await.unwrap().revision;
        let store =
            crate::scheduler::credentials::AutomationCredentialStore::open(&runtime.root, None)
                .unwrap();
        let metadata = store
            .set(
                crate::scheduler::credentials::CredentialIdentity {
                    id: "fixture-token".into(),
                    origin: Self::ORIGIN.into(),
                    header: "authorization".into(),
                    tenant: "fixture-tenant".into(),
                    principal: "fixture-reader".into(),
                    scope: vec!["read".into()],
                },
                "fixture-secret".into(),
                None,
            )
            .unwrap();
        let binding = refact_scheduler_core::sources::CredentialBinding {
            reference: metadata.identity.id.clone(),
            header: metadata.identity.header.clone(),
            scheme: Some("Bearer".into()),
            expected_identity_revision: Some(metadata.identity_revision.clone()),
        };
        let policy = refact_scheduler_core::sources::SourcePolicy {
            credential_bindings: vec![binding.clone()],
            ..Default::default()
        };
        runtime
            .automation
            .set_policy(&id.to_string(), Self::SOURCE, policy.clone())
            .await
            .unwrap();
        let mut session = crate::chat::types::ChatSession::new(Self::CHAT.into());
        session.thread.model = Self::MODEL.into();
        session.work_project_root = Some(runtime.root.clone());
        app.chat
            .sessions
            .write()
            .await
            .insert(Self::CHAT.into(), Arc::new(Mutex::new(session)));
        assert!(
            Arc::ptr_eq(
                &super::runtime(&app, &Self::caller()).await.unwrap(),
                &runtime
            ),
            "the tool call works in the host's app runtime, with its source service"
        );
        Self {
            _dir: dir,
            app,
            runtime,
            id,
            revision,
            definition,
            policy,
            store,
            binding,
        }
    }

    async fn digest(&self) -> String {
        self.runtime
            .automation
            .source_config_digest(&self.id.to_string(), Self::SOURCE)
            .await
            .unwrap()
    }

    /// The source's grant through the app's tool entry point, for the published revision.
    fn grant(&self) -> tokio::task::JoinHandle<Result<serde_json::Value, String>> {
        let (app, id, revision) = (self.app.clone(), self.id, self.revision.clone());
        tokio::spawn(async move {
            execute_tool_source_control(
                &app,
                Self::caller(),
                id,
                Self::SOURCE.into(),
                "grant".into(),
                &revision,
            )
            .await
        })
    }

    /// Whether the binding is authorized for the configuration `digest`.
    fn bound_for(&self, digest: &str) -> bool {
        self.store.is_authorized(
            &refact_scheduler_core::sources::CredentialContext {
                app_id: &self.id.to_string(),
                source_id: Self::SOURCE,
                config_digest: digest,
                origin: Self::ORIGIN,
            },
            &self.binding,
        )
    }

    async fn granted(&self) -> bool {
        let (granted, _) = self
            .runtime
            .automation
            .grants_for_test(&self.id.to_string(), Self::SOURCE)
            .await
            .expect("the source is configured");
        granted
    }
}

/// The grant of a published app's source through its tool entry point binds the credential its
/// policy references and grants the source.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_grant_binds_and_grants_the_published_source() {
    let source = GrantedSource::new().await;
    let approved = source.digest().await;
    joined(source.grant()).await.unwrap().unwrap();
    assert!(
        source.bound_for(&approved),
        "the grant did not bind the credential"
    );
    assert!(source.granted().await, "the grant did not grant the source");
}

/// A grant holds for exactly the published revision it was asked for: another engine sharing the
/// source service configures another revision of the app before the approval reads the source,
/// and the grant binds and grants nothing, although only the revision changed (the source's
/// definition and policy, so its configuration digest, are the same).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_grant_refuses_another_revision_configured_before_its_snapshot() {
    use crate::scheduler::source_authorization::tests::{HeldStep, Step};
    let source = GrantedSource::new().await;
    let approved = source.digest().await;
    let mut snapshot = HeldStep::at(&source.runtime.root, Step::Snapshot);
    let grant = source.grant();
    snapshot.held().await;
    source
        .runtime
        .automation
        .configure(
            &source.id.to_string(),
            "another-revision".into(),
            vec![source.definition.clone()],
        )
        .await
        .unwrap();
    assert_eq!(source.digest().await, approved, "only the revision changed");
    snapshot.release();
    assert_eq!(
        joined(grant).await.unwrap().err().as_deref(),
        Some(crate::scheduler::source_authorization::CHANGED)
    );
    assert!(
        !source.bound_for(&approved),
        "another revision got the binding approved for the published one"
    );
    assert!(
        !source.granted().await,
        "another revision was granted on the published one's approval"
    );
}

/// A grant holds for the source's policy as the host had applied it when the grant was asked for:
/// the policy changes independently of publication, and another engine sharing the source service
/// applies another one at the same revision before the approval reads the source. The grant then
/// binds and grants nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_grant_refuses_a_policy_applied_before_its_snapshot() {
    use crate::scheduler::source_authorization::tests::{HeldStep, Step};
    let source = GrantedSource::new().await;
    let approved = source.digest().await;
    let mut snapshot = HeldStep::at(&source.runtime.root, Step::Snapshot);
    let grant = source.grant();
    snapshot.held().await;
    source
        .runtime
        .automation
        .set_policy(
            &source.id.to_string(),
            GrantedSource::SOURCE,
            refact_scheduler_core::sources::SourcePolicy {
                timeout_ms: source.policy.timeout_ms + 5_000,
                ..source.policy.clone()
            },
        )
        .await
        .unwrap();
    let replaced = source.digest().await;
    assert_ne!(replaced, approved);
    let configured = source
        .runtime
        .automation
        .source_snapshot(&source.id.to_string(), GrantedSource::SOURCE)
        .await
        .unwrap();
    assert_eq!(
        (
            configured.app_revision.as_deref(),
            serde_json::to_value(&configured.definition).unwrap(),
        ),
        (
            Some(source.revision.as_str()),
            serde_json::to_value(&source.definition).unwrap(),
        ),
        "only the policy changed"
    );
    snapshot.release();
    assert_eq!(
        joined(grant).await.unwrap().err().as_deref(),
        Some(crate::scheduler::source_authorization::CHANGED)
    );
    assert!(
        !source.bound_for(&approved) && !source.bound_for(&replaced),
        "the replaced policy got a binding on the approval of the one it replaced"
    );
    assert!(
        !source.granted().await,
        "the replaced policy was granted on the approval of the one it replaced"
    );
}

// Agent capability layer: a bound chat calls a published App's typed tools without a view.

#[cfg(unix)]
const AGENT_MODEL: &str = "test/model";

/// A project whose chats run a registered model, so they can call App tools as agents.
#[cfg(unix)]
async fn agent_project(chats: &[&str]) -> (crate::app_state::AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let root = dunce::canonicalize(dir.path()).unwrap();
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &root).await;
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        AGENT_MODEL.into(),
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: AGENT_MODEL.into(),
                ..Default::default()
            },
            ..Default::default()
        }),
    );
    crate::global_context::tests::install_stamped_caps(
        &gcx,
        Arc::new(caps),
        chrono::Utc::now().timestamp() as u64,
    )
    .await;
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    for chat in chats {
        let mut session = crate::chat::types::ChatSession::new((*chat).into());
        session.thread.model = AGENT_MODEL.into();
        session.work_project_root = Some(root.clone());
        app.chat
            .sessions
            .write()
            .await
            .insert((*chat).into(), Arc::new(Mutex::new(session)));
    }
    (app, dir)
}

#[cfg(unix)]
fn agent(chat: &str) -> Caller {
    Caller::Tool {
        chat_id: chat.into(),
        model: Some(AGENT_MODEL.into()),
    }
}

/// Binds the App in the chat's workspace, as attach does, and returns the new binding.
#[cfg(unix)]
async fn bind_app(app: &crate::app_state::AppState, chat: &str, app_id: uuid::Uuid) -> uuid::Uuid {
    let binding = uuid::Uuid::new_v4();
    let session = app.chat.sessions.read().await[chat].clone();
    session.lock().await.thread.app_workspace = Some(
        serde_json::from_value(json!({
            "schema_version":1,"revision":1,"bindings":[{"binding_id":binding,"app_id":app_id}],
            "layout":{"kind":"leaf","tabs":[{"kind":"chat","ref":"self"},{"kind":"app","binding_id":binding}],"active":0}
        }))
        .unwrap(),
    );
    binding
}

/// Creates an App from the shipped Test Explorer template and publishes it.
/// Returns the App and its published revision.
#[cfg(unix)]
async fn publish_test_explorer(app: &crate::app_state::AppState) -> (uuid::Uuid, String) {
    let created = execute(
        app,
        Caller::Host,
        Command::Create {
            slug: "tests".into(),
            name: "Test Explorer".into(),
        },
    )
    .await
    .unwrap();
    let id = serde_json::from_value(created["manifest"]["app_id"].clone()).unwrap();
    let draft = execute(
        app,
        Caller::Host,
        Command::Scaffold {
            app_id: id,
            expected_revision: created["revision"].as_str().unwrap().into(),
            template: "test-explorer".into(),
        },
    )
    .await
    .unwrap();
    let revision = draft["revision"].as_str().unwrap().to_owned();
    execute(
        app,
        Caller::Host,
        Command::Publish {
            app_id: id,
            expected_revision: revision.clone(),
        },
    )
    .await
    .unwrap();
    (id, revision)
}

/// An agent capability request: a binding and a published revision, never view credentials.
#[cfg(unix)]
fn capability(
    app_id: uuid::Uuid,
    revision: &str,
    binding_id: Option<uuid::Uuid>,
    op: &str,
    params: serde_json::Value,
) -> Command {
    Command::Capability {
        app_id,
        expected_revision: revision.into(),
        view_id: None,
        view_token: None,
        binding_id,
        op: op.into(),
        params,
    }
}

#[cfg(unix)]
fn search(query: &str) -> Command {
    Command::ToolSearch {
        query: query.into(),
    }
}

/// The `app_event` payloads the runtime journaled on one channel.
#[cfg(unix)]
fn app_events(runtime: &AppRuntime, channel: &str) -> Vec<serde_json::Value> {
    runtime
        .events
        .snapshot()
        .into_iter()
        .filter(|e| e.kind == "app_event" && e.data["channel"] == channel)
        .map(|e| e.data)
        .collect()
}

#[cfg(unix)]
#[tokio::test]
async fn published_test_explorer_tools_reach_a_bound_agent_but_never_its_draft() {
    let (app, _dir) = agent_project(&["explorer"]).await;
    let (id, published) = publish_test_explorer(&app).await;
    let read = |path: &str| Command::ReadFile {
        app_id: id,
        path: path.into(),
    };
    let ui = execute(&app, Caller::Host, read("ui/index.html"))
        .await
        .unwrap();
    assert_eq!(
        ui["content"],
        include_str!("templates/test-explorer.html"),
        "the published UI is not the shipped Test Explorer template"
    );
    let manifest = execute(&app, Caller::Host, read("app.json")).await.unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_str(manifest["content"].as_str().unwrap()).unwrap();
    assert_eq!(manifest["datasets"][0]["dataset_id"], "tests");
    assert_eq!(
        execute(&app, agent("explorer"), search("")).await.unwrap()["tools"],
        json!([]),
        "an unbound chat discovered published tools"
    );
    let binding = bind_app(&app, "explorer", id).await;
    let tool_ids = |tools: &serde_json::Value, pointer: &str| -> Vec<String> {
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.pointer(pointer).unwrap().as_str().unwrap().to_owned())
            .collect()
    };
    let described = execute(
        &app,
        agent("explorer"),
        capability(id, &published, Some(binding), "describe", json!({})),
    )
    .await
    .unwrap();
    let published_tools = tool_ids(&described["tools"], "/tool_id");
    for tool in [
        "list_tests",
        "slowest_tests",
        "test_summary",
        "record_results",
        "replace_results",
        "run_tests",
    ] {
        assert!(
            published_tools.iter().any(|t| t == tool),
            "{tool} missing from {published_tools:?}"
        );
    }
    // No view is registered anywhere in this test: discovery only needs the chat's binding.
    let everything = execute(&app, agent("explorer"), search("")).await.unwrap();
    assert_eq!(everything["truncated"], false);
    assert_eq!(
        tool_ids(&everything["tools"], "/tool/tool_id"),
        published_tools
    );
    for hit in everything["tools"].as_array().unwrap() {
        assert_eq!(hit["app_id"], json!(id));
        assert_eq!(hit["binding_id"], json!(binding));
        assert_eq!(hit["expected_revision"], json!(published));
    }

    // Draft a new tool and UI without publishing them.
    let mut probe = manifest["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["tool_id"] == "list_tests")
        .unwrap()
        .clone();
    probe["tool_id"] = json!("draft_probe");
    probe["description"] = json!("Unpublished probe of the draft.");
    manifest["tools"].as_array_mut().unwrap().push(probe);
    let write = |path: &str, text: String| refact_apps_core::DraftEdit::Write {
        path: path.into(),
        content: refact_apps_core::ResourceContent::Text(text),
    };
    let draft = execute(
        &app,
        Caller::Host,
        Command::Batch {
            app_id: id,
            expected_revision: published.clone(),
            edits: vec![
                write("app.json", serde_json::to_string_pretty(&manifest).unwrap()),
                write("ui/index.html", "<main>draft-only-marker</main>".into()),
            ],
        },
    )
    .await
    .unwrap();
    let drafted = draft["revision"].as_str().unwrap().to_owned();
    assert_ne!(drafted, published);
    assert_eq!(
        execute(&app, agent("explorer"), search("draft_probe"))
            .await
            .unwrap()["tools"],
        json!([]),
        "a draft tool is discoverable"
    );
    let call = |revision: &str, tool: &str| {
        capability(
            id,
            revision,
            Some(binding),
            "call",
            json!({"tool":tool,"arguments":{}}),
        )
    };
    assert!(
        execute(&app, agent("explorer"), call(&published, "draft_probe"))
            .await
            .is_err(),
        "a draft tool ran against the published revision"
    );
    assert!(
        execute(
            &app,
            agent("explorer"),
            capability(id, &drafted, Some(binding), "describe", json!({}))
        )
        .await
        .is_err(),
        "an unpublished revision is addressable"
    );
    let published_document = document(&app, id, Some("explorer".into()), Some(binding))
        .await
        .unwrap();
    assert!(!published_document["html"]
        .as_str()
        .unwrap()
        .contains("draft-only-marker"));
    let listed = execute(&app, agent("explorer"), call(&published, "list_tests"))
        .await
        .unwrap();
    assert_eq!(listed["kind"], "query_result");
    assert_eq!(listed["total"], 0);

    // Publishing moves discovery and calls to the new revision and retires the old one.
    execute(
        &app,
        Caller::Host,
        Command::Publish {
            app_id: id,
            expected_revision: drafted.clone(),
        },
    )
    .await
    .unwrap();
    let found = execute(&app, agent("explorer"), search("draft_probe"))
        .await
        .unwrap();
    assert_eq!(tool_ids(&found["tools"], "/tool/tool_id"), ["draft_probe"]);
    assert_eq!(found["tools"][0]["expected_revision"], json!(drafted));
    assert!(
        execute(&app, agent("explorer"), call(&published, "list_tests"))
            .await
            .is_err(),
        "a superseded revision still runs"
    );
    execute(&app, agent("explorer"), call(&drafted, "draft_probe"))
        .await
        .unwrap();
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn agent_capabilities_and_present_stay_within_the_callers_own_binding() {
    let (app, _dir) = agent_project(&["owner", "intruder"]).await;
    let (id, revision) = publish_test_explorer(&app).await;
    let binding = bind_app(&app, "owner", id).await;
    let runtime = runtime(&app, &Caller::Host).await.unwrap();
    assert!(
        execute(&app, Caller::Host, search("")).await.is_err(),
        "tool discovery without an agent chat"
    );
    assert_eq!(
        execute(&app, agent("intruder"), search("")).await.unwrap()["tools"],
        json!([]),
        "another chat's binding is discoverable"
    );
    let write = |binding_id| {
        capability(
            id,
            &revision,
            binding_id,
            "upsert",
            json!({"dataset":"tests","expected_revision":0,"rows":[{"id":"x","name":"x","status":"failed"}]}),
        )
    };
    assert!(
        execute(&app, agent("intruder"), write(Some(binding)))
            .await
            .is_err(),
        "another chat's binding accepted"
    );
    assert!(
        execute(&app, agent("owner"), write(None)).await.is_err(),
        "an agent capability ran without a binding"
    );
    let mut with_view = write(Some(binding));
    let Command::Capability {
        view_id, ..
    } = &mut with_view
    else {
        unreachable!()
    };
    *view_id = Some(uuid::Uuid::new_v4());
    assert!(
        execute(&app, agent("owner"), with_view).await.is_err(),
        "an agent capability accepted view credentials"
    );
    assert!(
        execute(
            &app,
            Caller::HostChat {
                chat_id: "owner".into()
            },
            write(Some(binding))
        )
        .await
        .is_err(),
        "a host chat wrote without a registered view"
    );
    let present = |chat: &str, binding_id| Command::ToolEventEmit {
        app_id: id,
        chat_id: Some(chat.into()),
        binding_id: Some(binding_id),
        channel: "present".into(),
        data: json!({"filters":{"status":"failed"}}),
    };
    for (caller, command) in [
        (agent("intruder"), present("owner", binding)),
        (agent("intruder"), present("intruder", binding)),
        (Caller::Host, present("owner", binding)),
    ] {
        assert!(execute(&app, caller, command).await.is_err());
    }
    assert!(
        app_events(&runtime, "present").is_empty()
            && app_events(&runtime, "dataset_changed").is_empty(),
        "a refused request emitted an event"
    );
    assert_eq!(
        execute(&app, agent("owner"), present("owner", binding))
            .await
            .unwrap()["accepted"],
        true
    );
    let presented = app_events(&runtime, "present");
    assert_eq!(presented.len(), 1);
    assert_eq!(presented[0]["app_id"], json!(id));
    assert_eq!(presented[0]["chat_id"], "owner");
    assert_eq!(presented[0]["binding_id"], json!(binding));
    assert_eq!(presented[0]["data"], json!({"filters":{"status":"failed"}}));

    // A chat's own binding of the same App keeps separate dataset rows.
    let own = bind_app(&app, "intruder", id).await;
    assert_eq!(
        execute(&app, agent("intruder"), write(Some(own)))
            .await
            .unwrap()["revision"],
        1
    );
    let owner_rows = execute(
        &app,
        agent("owner"),
        capability(
            id,
            &revision,
            Some(binding),
            "query",
            json!({"dataset":"tests"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(owner_rows["revision"], 0, "bindings share dataset rows");
    assert_eq!(owner_rows["total"], 0, "bindings share dataset rows");
    let changed = app_events(&runtime, "dataset_changed");
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["chat_id"], "intruder");
    assert_eq!(changed[0]["binding_id"], json!(own));
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_explorer_dataset_writes_are_compare_and_swap_and_queries_see_them() {
    let (app, _dir) = agent_project(&["agent"]).await;
    let (id, revision) = publish_test_explorer(&app).await;
    let binding = bind_app(&app, "agent", id).await;
    let runtime = runtime(&app, &Caller::Host).await.unwrap();
    let app = &app;
    let revision = revision.as_str();
    let request = move |op: &str, params: serde_json::Value| {
        execute(
            app,
            agent("agent"),
            capability(id, revision, Some(binding), op, params),
        )
    };
    let first = request(
        "upsert",
        json!({"dataset":"tests","expected_revision":0,"rows":[
            {"id":"cart::total","suite":"cart","name":"total","status":"failed","duration_ms":30,"message":"expected 3"},
            {"id":"cart::empty","suite":"cart","name":"empty","status":"passed","duration_ms":5}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(first["kind"], "mutation_result");
    assert_eq!(first["revision"], 1);
    assert_eq!(first["inserted"], 2);
    let record = first["source_records"][0]["path"].as_str().unwrap();
    assert!(record.contains(".local"), "{record}");
    let stale = request(
        "upsert",
        json!({"dataset":"tests","expected_revision":0,"rows":[{"id":"cart::lost","name":"lost","status":"failed"}]}),
    )
    .await
    .unwrap_err();
    assert!(stale.contains("conflict"), "{stale}");
    let merged = request(
        "upsert",
        json!({"dataset":"tests","expected_revision":1,"merge":true,"rows":[{"id":"cart::empty","status":"failed","message":"flaky"}]}),
    )
    .await
    .unwrap();
    assert_eq!(merged["revision"], 2);
    assert_eq!(merged["updated"], 1);
    let failed = request(
        "query",
        json!({"dataset":"tests","filter":{"op":"eq","field":"status","value":"failed"},"sort":[{"field":"id"}]}),
    )
    .await
    .unwrap();
    assert_eq!(failed["kind"], "query_result");
    assert_eq!(failed["revision"], 2);
    assert_eq!(failed["total"], 2);
    assert_eq!(failed["rows"][0]["id"], "cart::empty");
    assert_eq!(failed["rows"][0]["message"], "flaky");
    assert_eq!(
        failed["rows"][0]["duration_ms"], 5,
        "merge dropped untouched fields"
    );
    assert_eq!(failed["rows"][1]["id"], "cart::total");
    let summary = request(
        "call",
        json!({"tool":"test_summary","arguments":{"suite":"cart"}}),
    )
    .await
    .unwrap();
    assert_eq!(
        summary["rows"],
        json!([{"status":"failed","tests":2,"total_duration_ms":35,"slowest_ms":30}])
    );
    let results = |expected: u64| {
        json!({"tool":"record_results","arguments":{
            "expected_revision":expected,"reported_at":1700000000000_i64,
            "rows":[{"id":"cart::tax","suite":"cart","name":"tax","status":"ok","duration_ms":7}]
        }})
    };
    let recorded = request("call", results(2)).await.unwrap();
    assert_eq!(recorded["kind"], "mutation_result");
    assert_eq!(recorded["revision"], 3);
    assert_eq!(recorded["inserted"], 1);
    assert!(request("call", results(2))
        .await
        .unwrap_err()
        .contains("conflict"));
    let passed = request(
        "call",
        json!({"tool":"list_tests","arguments":{"status":"passed"}}),
    )
    .await
    .unwrap();
    assert_eq!(passed["revision"], 3);
    assert_eq!(passed["total"], 1);
    assert_eq!(passed["rows"][0]["id"], "cart::tax");
    assert_eq!(passed["rows"][0]["status"], "passed");
    assert_eq!(passed["rows"][0]["updated_at"], 1700000000000_i64);
    let changed: Vec<_> = app_events(&runtime, "dataset_changed")
        .into_iter()
        .map(|event| {
            assert_eq!(event["app_id"], json!(id));
            assert_eq!(event["chat_id"], "agent");
            assert_eq!(event["binding_id"], json!(binding));
            assert_eq!(event["data"]["dataset"], "tests");
            event["data"]["revision"].clone()
        })
        .collect();
    assert_eq!(
        changed,
        [json!(1), json!(2), json!(3)],
        "refused writes emitted"
    );
    crate::apps::runtimes(&app.gcx).shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_explorer_run_tests_is_a_proposal_that_executes_nothing() {
    let (app, dir) = agent_project(&["runner"]).await;
    let (id, revision) = publish_test_explorer(&app).await;
    let binding = bind_app(&app, "runner", id).await;
    let runtime = runtime(&app, &Caller::Host).await.unwrap();
    let mut spawned = app.gcx.exec_registry.subscribe_spawn();
    let before = app
        .gcx
        .exec_registry
        .list(crate::exec::ExecProcessFilter::default())
        .await
        .len();
    let run = |binding_id: Option<uuid::Uuid>, arguments: serde_json::Value| {
        capability(
            id,
            &revision,
            binding_id,
            "call",
            json!({"tool":"run_tests","arguments":arguments}),
        )
    };
    let proposal = execute(&app, agent("runner"), run(Some(binding), json!({})))
        .await
        .unwrap();
    assert_eq!(proposal["kind"], "recipe_request");
    assert_eq!(proposal["status"], "proposed");
    assert_eq!(proposal["executed"], false);
    assert_eq!(proposal["tool_id"], "run_tests");
    assert_eq!(
        proposal["recipe_id"],
        refact_apps_core::TEST_EXPLORER_RECIPE_ID
    );
    assert_eq!(proposal["output_tool"], "record_results");
    for (binding_id, arguments) in [
        (Some(binding), json!({"command":"touch pwned"})),
        (None, json!({})),
        (Some(uuid::Uuid::new_v4()), json!({})),
    ] {
        assert!(
            execute(&app, agent("runner"), run(binding_id, arguments))
                .await
                .is_err(),
            "run_tests accepted a command or a foreign binding"
        );
    }
    assert_eq!(
        app.gcx
            .exec_registry
            .list(crate::exec::ExecProcessFilter::default())
            .await
            .len(),
        before,
        "a proposal registered a process"
    );
    assert!(
        matches!(
            spawned.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "a proposal spawned a process"
    );
    assert!(!dir.path().join("pwned").exists());
    let untouched = execute(
        &app,
        agent("runner"),
        capability(
            id,
            &revision,
            Some(binding),
            "query",
            json!({"dataset":"tests"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(untouched["revision"], 0);
    assert_eq!(untouched["total"], 0);
    assert!(app_events(&runtime, "dataset_changed").is_empty());
    crate::apps::runtimes(&app.gcx).shutdown().await;
}
