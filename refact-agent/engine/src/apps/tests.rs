use refact_runtime_api::event_bus::{
    ControlEnvelope, ControlRecord, ControlRequest, Interest, TopicKey, WireRecord,
};
use crate::event_bus::{
    self,
    hub::{Connection, Partition, Principal},
};

pub(crate) async fn subscribe(app: &crate::app_state::AppState, keys: Vec<TopicKey>) -> Connection {
    let principal = Principal::new("apps-tests".into());
    let mut conn = app
        .gcx
        .event_bus
        .open(principal.clone(), event_bus::identity(&app.gcx))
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
                        })
                        .collect(),
                ),
                reset: None,
            },
            |key| {
                event_bus::validate_project_key(key, event_bus::project_id(&app.gcx))
                    .map(|_| Partition::Project)
            },
            |_| true,
        )
        .unwrap();
    conn
}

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

#[cfg(unix)]
#[tokio::test]
async fn worker_http_accepts_large_state_without_weakening_view_origin_or_cas() {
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
    let router = crate::http::routers::make_refact_http_server(app.clone());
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
        .oneshot(request(bytes.clone(), "http://localhost:8001"))
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let denied = router
        .clone()
        .oneshot(request(bytes, "null"))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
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
    app.gcx.apps.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_refuses_new_runtime_admission() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let host = gcx
        .apps
        .get(first.path().into(), gcx.clone())
        .await
        .unwrap();
    gcx.shutdown_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    gcx.apps.shutdown().await;
    let result = gcx.apps.get(second.path().into(), gcx.clone()).await;
    let refused = matches!(&result, Err(error) if error.contains("shut"));
    gcx.apps.shutdown().await;
    drop(host);
    assert!(refused, "registry admitted a runtime after shutdown");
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
    app.gcx.apps.shutdown().await;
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
    let (root, _) = crate::caps::project_model_defaults_state(gcx.clone()).await;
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

    // The process adapter pins the registered worktree, not the project root.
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
    host.automation
        .configure(
            &id.to_string(),
            "process-revision".into(),
            vec![process_def.clone()],
        )
        .await
        .unwrap();
    host.process_sources
        .sync(
            &id.to_string(),
            "process-revision",
            &[process_def.clone()],
            "worktree-chat",
        )
        .await
        .unwrap();
    {
        let mut owner = session.lock().await;
        owner.thread.worktree = None;
    }
    // Same project but different checkout: old process cannot be reauthorized.
    assert!(host
        .process_sources
        .sync(
            &id.to_string(),
            "process-revision",
            &[process_def],
            "worktree-chat"
        )
        .await
        .is_err());
    session.lock().await.thread.worktree = Some(registry.records[0].meta.clone());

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
    let records = preflight_tool_records(&app, &tool).await.unwrap();
    assert!(records.iter().any(|record| record
        .path
        .starts_with(source.join(".refact/apps/shared").to_str().unwrap())));
    app.gcx.privacy_policy_load.write().unwrap().policy = Arc::new(refact_privacy::PrivacyPolicy {
        zones: vec![refact_privacy::Zone {
            name: "private-app".into(),
            patterns: vec![format!("{}/**", source.join(".refact/apps").display())],
            send_to: vec!["other".into()],
            on_shell_read: refact_privacy::ShellBehavior::Withhold,
        }],
        ..Default::default()
    });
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
    app.gcx.apps.shutdown().await;
}

async fn next_apps_snapshot(
    label: &str,
    conn: &mut Connection,
    expected: refact_runtime_api::event_bus::Topic,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let mut last = None;
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), async {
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
    result.unwrap_or_else(|_| panic!("Apps bus snapshot {label}: last frame {last:?}"))
}

#[tokio::test]
async fn apps_bus_projects_catalog_store_mutation_and_stream_renewal_is_not_required() {
    use refact_runtime_api::event_bus::Topic;

    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    event_bus::apps_topics::start(&app.gcx);
    let catalog = event_bus::project_key(&app.gcx, Topic::AppsCatalog);
    let generic = event_bus::project_key(&app.gcx, Topic::AppsViews);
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
        vec![event_bus::project_key(&app.gcx, Topic::AppsViews)],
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
    app.gcx.apps.shutdown().await;
}

#[tokio::test]
async fn apps_bus_retained_sources_follow_current_authorization() {
    use refact_runtime_api::event_bus::Topic;

    let dir = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let runtime = runtime(&app, &Caller::Host).await.unwrap();
    let mut created = runtime.store.create("fixture", "Fixture").await.unwrap();
    created.manifest.sources.push(refact_apps_core::SourceDefinition {
        source_id: "reading".into(),
        channel: "display".into(),
        driver: refact_apps_core::SourceDriver::Manual,
        permissions: vec![],
    });
    let draft = runtime.store.write_file(
        "fixture",
        "app.json",
        serde_json::to_vec(&created.manifest).unwrap(),
        &created.revision,
    ).await.unwrap();
    let id = draft.manifest.app_id;
    let app_id = id.to_string();
    execute(&app, Caller::Host, Command::Publish {
        app_id: id,
        expected_revision: draft.revision,
    }).await.unwrap();

    let source = "reading";
    let automation = &runtime.automation;
    automation.set_grant(&app_id, source, true).await.unwrap();
    event_bus::apps_topics::start(&app.gcx);
    let (mut stream, view_id, _) = subscribe_view(&app, None, id, None).await;
    execute(&app, Caller::Host, Command::ViewRegister {
        view_id,
        app_id: id,
        chat_id: None,
        binding_id: None,
    }).await.unwrap();
    next_apps_snapshot("authorized view has demand", &mut stream, Topic::AppsViews, |frame| {
        frame["sources"][0]["status"] == "running"
    }).await;

    let live = json!({"fixture_reading": 41});
    let fresh = json!({"fixture_reading": 42});
    let has_journal_value = |frame: &serde_json::Value, value: &serde_json::Value| {
        frame["events"].as_array().unwrap().iter().any(|event| {
            event["kind"] == "source" && event["data"]["data"] == *value
        })
    };
    let contains_value = |frame: &serde_json::Value, value: &serde_json::Value| {
        (frame["sources"][0]["data"] == *value, has_journal_value(frame, value))
    };
    automation.publish(&app_id, source, live.clone()).await.unwrap();
    next_apps_snapshot("authorized observation", &mut stream, Topic::AppsViews, |frame| {
        contains_value(frame, &live) == (true, true)
    }).await;

    // Markers are emitted only after the transition has returned. No timed
    // absence or scheduler timing assumptions in the negative assertions.
    let mark = |name| {
        runtime.events.emit("app_event", json!({"app_id": id, "fixture": name}));
        name
    };
    let marked = |name| move |frame: &serde_json::Value| {
        frame["events"].as_array().unwrap().iter().any(|event| {
            event["kind"] == "app_event" && event["data"]["fixture"] == name
        })
    };

    automation.pause(&app_id, source, true).await.unwrap();
    let paused = next_apps_snapshot("paused source", &mut stream, Topic::AppsViews,
        marked(mark("paused"))).await;
    assert_eq!(contains_value(&paused, &live), (true, true), "pause is not revocation");
    automation.pause(&app_id, source, false).await.unwrap();
    let consumer = format!("view:{view_id}");
    automation.set_demand(&app_id, source, &consumer, false).await.unwrap();
    let idle = next_apps_snapshot("idle source", &mut stream, Topic::AppsViews,
        marked(mark("idle"))).await;
    assert_eq!(idle["sources"][0]["status"], "passive");
    assert_eq!(contains_value(&idle, &live), (true, true), "lost demand is not revocation");
    automation.set_demand(&app_id, source, &consumer, true).await.unwrap();

    automation.set_grant(&app_id, source, false).await.unwrap();
    let revoked = next_apps_snapshot("revoked source", &mut stream, Topic::AppsViews,
        marked(mark("revoked"))).await;
    assert_eq!(automation.snapshot(&app_id).await[0].data, Some(live.clone()));
    automation.set_grant(&app_id, source, true).await.unwrap();
    let regranted = next_apps_snapshot("regranted without new data", &mut stream, Topic::AppsViews,
        marked(mark("regranted"))).await;
    assert_eq!(
        (contains_value(&revoked, &live), contains_value(&regranted, &live)),
        ((false, false), (false, false)),
        "revocation and regrant must not project old snapshot or journal data"
    );
    automation.publish(&app_id, source, fresh.clone()).await.unwrap();
    let current = next_apps_snapshot("new observation", &mut stream, Topic::AppsViews, |frame| {
        contains_value(frame, &fresh) == (true, true)
    }).await;
    assert_eq!(contains_value(&current, &live), (false, false));

    use refact_scheduler_core::sources::SourcePolicy;
    automation.set_policy(&app_id, source, SourcePolicy {
        stale_after_ms: 8_000,
        ..Default::default()
    }).await.unwrap();
    automation.set_grant(&app_id, source, true).await.unwrap();
    let replaced = next_apps_snapshot("replaced source policy", &mut stream, Topic::AppsViews,
        marked(mark("replaced"))).await;
    assert_eq!(contains_value(&replaced, &fresh), (false, false));
    app.gcx.apps.shutdown().await;
}

#[tokio::test]
async fn apps_bus_authorization_and_legacy_routes_return_not_found() {
    use axum::{
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use hyper::body::HttpBody;
    use tower::ServiceExt;

    let mut gcx = crate::global_context::tests::make_test_gcx().await;
    std::sync::Arc::get_mut(&mut gcx).unwrap().cmdline.http_host = Some("127.0.0.1".into());
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let router = crate::http::routers::v1::make_v1_router(app.clone()).with_state(app);
    let peer = ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 54321)));
    for path in ["/apps", "/apps/subscribe"] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .extension(peer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    for observation in [false, true] {
        let request = |uri: &str| {
            let builder = Request::builder().uri(uri).extension(peer);
            if observation {
                builder.header("x-refact-observation", "1")
            } else {
                builder
            }
        };
        let initial = router
            .clone()
            .oneshot(request("/event-bus").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(initial.status(), StatusCode::OK);
        let mut stream = initial.into_body();
        let first = stream.data().await.unwrap().unwrap();
        let hello: serde_json::Value =
            serde_json::from_slice(first.strip_prefix(b"data:").unwrap()).unwrap();
        let conn = &hello["payload"]["connection_id"];
        let project = &hello["payload"]["identity"]["project_id"];
        let call = |key: serde_json::Value| {
            let wire = json!({"connection_id":conn,"request_id":1,"replace":[key]});
            router.clone().oneshot(
                request("/event-bus/control")
                    .method("POST")
                    .header("content-type", "application/json")
                    .body(Body::from(wire.to_string()))
                    .unwrap(),
            )
        };
        for topic in ["apps.catalog", "apps.views"] {
            let key = |scope: serde_json::Value| json!({"topic":topic,"scope":scope});
            if observation {
                let response = call(key(json!({"kind":"project","project_id":project})))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            } else {
                for (scope, expected) in [
                    (
                        json!({"kind":"project","project_id":"wrong-project"}),
                        StatusCode::FORBIDDEN,
                    ),
                    (
                        json!({"kind":"project","project_id":project,"variant":"invalid-selector"}),
                        StatusCode::BAD_REQUEST,
                    ),
                    (
                        json!({"kind":"project","project_id":project,"chat_id":"missing-chat"}),
                        if topic == "apps.views" {
                            StatusCode::NOT_FOUND
                        } else {
                            StatusCode::BAD_REQUEST
                        },
                    ),
                ] {
                    assert_eq!(
                        call(key(scope)).await.unwrap().status(),
                        expected,
                        "{topic}"
                    );
                }
            }
        }
    }
}
