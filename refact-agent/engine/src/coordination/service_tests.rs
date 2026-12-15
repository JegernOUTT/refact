use super::error::WorkError;
use super::service::*;
use super::types::*;
use super::scope::WorkCaller;
use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use std::sync::Arc;
use serial_test::serial;
use tokio::sync::Mutex;

async fn fixture() -> (AppState, tempfile::TempDir, WorkCaller) {
    let dir = tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        dir.path().join("cache"),
        dir.path().join("config"),
    )
    .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let app = AppState::from_gcx(gcx).await;
    let caller = WorkCaller {
        source_root: dir.path().into(),
        checkout_root: dir.path().into(),
        root_chat_id: Some("caller".into()),
        principal: "caller".into(),
        model: Some(crate::caps::BaseModelRecord {
            id: "trusted/model".into(),
            ..Default::default()
        }),
    };
    for id in ["a", "b", "c"] {
        let mut session = ChatSession::new(id.into());
        session.work_project_root = Some(dir.path().into());
        session.thread.title = format!("title {id}");
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), Arc::new(Mutex::new(session)));
    }
    (app, dir, caller)
}

#[serial(runtime_settings)]
#[tokio::test]
async fn retained_goal_inspection_is_scoped_and_omits_state() {
    use refact_privacy::{PrivacyPolicy, Zone};
    use refact_work_core::WorkKey;
    let (app, dir, mut caller) = fixture().await;
    let key = WorkKey::goal("deleted-parent:goal-id");
    let path = crate::chat::goal_retention::store_path(dir.path()).unwrap();
    let request = InspectRequest {
        selector: InspectSelector::Work {
            work_id: key.to_string(),
        },
        cursor: None,
        limit: None,
    };
    caller.model = None;
    assert_eq!(
        inspect(&app, &caller, request.clone())
            .await
            .unwrap_err()
            .code,
        WorkError::not_visible().code
    );
    assert!(
        !path.exists(),
        "inspection must not create the project database"
    );

    let (store, access) = crate::chat::goal_retention::open_store(dir.path())
        .await
        .unwrap();
    let retained = store
        .retain_unassigned_goal_work(
            &access,
            &key,
            "deleted-parent",
            serde_json::json!({"private_payload":"must-not-leave-store"}),
        )
        .await
        .unwrap();
    let visible = inspect(&app, &caller, request.clone()).await.unwrap();
    let result = serde_json::to_value(visible).unwrap();
    assert_eq!(result["page_unit"], "work");
    assert_eq!(result["returned"], 0);
    assert_eq!(result["rows"], serde_json::json!([]));
    assert_eq!(result["goal_work"]["key"], serde_json::json!(key));
    assert_eq!(
        result["goal_work"]["revision"],
        serde_json::json!(retained.revision)
    );
    assert!(result["goal_work"]["controller_chat_id"].is_null());
    assert!(!result.to_string().contains("must-not-leave-store"));

    caller.model = Some(crate::caps::BaseModelRecord {
        id: "trusted/model".into(),
        ..Default::default()
    });
    assert!(inspect(&app, &caller, request.clone()).await.is_ok());
    app.gcx.privacy_policy_load.write().unwrap().policy = Arc::new(PrivacyPolicy {
        zones: vec![Zone {
            name: "retained goals".into(),
            patterns: vec![path.to_string_lossy().into()],
            send_to: vec!["other".into()],
        }],
        ..Default::default()
    });
    crate::privacy::publish_test_filename_inputs(&app.gcx);
    assert_eq!(
        inspect(&app, &caller, request.clone())
            .await
            .unwrap_err()
            .code,
        WorkError::not_visible().code
    );

    let (foreign_app, foreign, mut foreign_caller) = fixture().await;
    foreign_caller.model = None;
    let (foreign_store, foreign_access) = crate::chat::goal_retention::open_store(foreign.path())
        .await
        .unwrap();
    let same_db_foreign_access = foreign_store.authorize(access.project().clone());
    foreign_store
        .retain_unassigned_goal_work(
            &same_db_foreign_access,
            &key,
            "foreign-backing-record",
            serde_json::json!(null),
        )
        .await
        .unwrap();
    assert_eq!(
        inspect(&foreign_app, &foreign_caller, request.clone())
            .await
            .unwrap_err()
            .code,
        WorkError::not_visible().code
    );
    foreign_store
        .retain_unassigned_goal_work(
            &foreign_access,
            &key,
            "foreign-project-record",
            serde_json::json!(null),
        )
        .await
        .unwrap();
    assert_eq!(
        inspect(&foreign_app, &foreign_caller, request)
            .await
            .unwrap()
            .goal_work
            .unwrap()
            .origin_chat_id,
        "foreign-project-record"
    );
}

/// Register one worktree against the fixture project exactly as the worktree
/// service persists it, and bind a live session to it.
async fn registered_worktree(
    app: &AppState,
    source: &std::path::Path,
    chat_id: &str,
) -> (
    crate::worktrees::service::WorktreeService,
    crate::worktrees::types::WorktreeMeta,
) {
    let service = crate::worktrees::service::WorktreeService::new_async(
        app.gcx.cache_dir.clone(),
        source.to_path_buf(),
    )
    .await
    .unwrap();
    let mut registry = service.load_registry().await.unwrap();
    let expected_registry = registry.clone();
    let id = "wt-removed";
    let root = service.worktree_path_for_id(id).unwrap();
    tokio::fs::create_dir_all(&root).await.unwrap();
    let meta = crate::worktrees::types::WorktreeMeta {
        id: id.to_string(),
        kind: "chat".to_string(),
        root: root.clone(),
        source_workspace_root: registry.source_workspace_root.clone(),
        repo_root: registry.source_workspace_root.clone(),
        branch: Some("feature".to_string()),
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
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            last_seen_at: None,
            references: Vec::new(),
            last_known_status: None,
        });
    service
        .compare_and_save_registry(&expected_registry, &registry)
        .await
        .unwrap();

    let mut session = ChatSession::new(chat_id.to_string());
    session.work_project_root = Some(source.to_path_buf());
    session.thread.title = "work in the worktree".into();
    session.thread.worktree = Some(meta.clone());
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.to_string(), Arc::new(Mutex::new(session)));
    (service, meta)
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn a_removed_worktree_stays_inspectable_but_stops_reading_as_an_active_location() {
    let (app, dir, caller) = fixture().await;
    let (service, meta) = registered_worktree(&app, dir.path(), "in-worktree").await;
    let touched = meta.root.join("touched.rs");
    std::fs::write(&touched, "hello").unwrap();
    crate::file_activity::record_read(Some("in-worktree"), &touched, "hello", 1, 1, 1, None);

    super::roots::reset_presence_cache_for_test();
    let live = overview(&app, &caller, WorkOverviewRequest::default())
        .await
        .unwrap();
    let live_row = live
        .rows
        .iter()
        .find(|row| row.chat_id.as_deref() == Some("in-worktree"))
        .unwrap();
    assert_eq!(live_row.root.presence, RootPresence::Present);
    assert!(live_row.root.presence.is_active_location());
    let inventory_request = InspectRequest {
        selector: InspectSelector::ProjectWorktrees {},
        cursor: None,
        limit: Some(1),
    };
    let frozen_inventory = inspect(&app, &caller, inventory_request.clone())
        .await
        .unwrap();

    let registry_before = std::fs::read(service.registry_path()).unwrap();
    std::fs::remove_dir_all(&meta.root).unwrap();
    super::roots::reset_presence_cache_for_test();

    let gone = overview(&app, &caller, WorkOverviewRequest::default())
        .await
        .unwrap();
    let gone_row = gone
        .rows
        .iter()
        .find(|row| row.chat_id.as_deref() == Some("in-worktree"))
        .unwrap();
    assert_eq!(gone_row.root.presence, RootPresence::Missing);
    assert!(!gone_row.root.presence.is_active_location());
    assert!(gone
        .roots
        .iter()
        .any(|root| root.id == meta.id && root.presence == RootPresence::Missing));
    let continued = inspect(
        &app,
        &caller,
        InspectRequest {
            cursor: frozen_inventory.page.next_cursor.clone(),
            ..inventory_request
        },
    )
    .await
    .unwrap();
    assert_eq!(
        continued.page.snapshot_id,
        frozen_inventory.page.snapshot_id
    );
    assert!(continued.page.snapshot_stale);
    assert!(continued
        .page
        .roots
        .iter()
        .all(|root| root.presence == RootPresence::Present));

    let inventory = inspect(
        &app,
        &caller,
        InspectRequest {
            selector: InspectSelector::ProjectWorktrees {},
            cursor: None,
            limit: Some(50),
        },
    )
    .await
    .unwrap();
    let listed = inventory
        .page
        .roots
        .iter()
        .find(|root| root.id == meta.id)
        .expect("a removed worktree stays an inspectable historical record");
    assert_eq!(listed.presence, RootPresence::Missing);

    // Reporting a missing root must never repair, prune or recreate anything.
    assert_eq!(
        std::fs::read(service.registry_path()).unwrap(),
        registry_before
    );
    assert!(!meta.root.exists());
    let reloaded = service.load_registry().await.unwrap();
    assert!(reloaded
        .records
        .iter()
        .any(|record| record.meta.id == meta.id));
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn ordinary_activity_preserves_immutable_page_rows_and_fresh_view_advances() {
    let (app, _dir, caller) = fixture().await;
    let request = WorkOverviewRequest {
        rows: Some(1),
        ..Default::default()
    };
    let first = overview(&app, &caller, request.clone()).await.unwrap();
    assert_eq!(first.total, 3);
    let continuation = WorkOverviewRequest {
        cursor: Some(first.next_cursor.clone().unwrap()),
        ..request.clone()
    };
    let second = overview(&app, &caller, continuation.clone()).await.unwrap();
    assert_ne!(first.rows[0].key, second.rows[0].key);
    let peer = app.chat.sessions.read().await.get("b").cloned().unwrap();
    {
        let mut peer = peer.lock().await;
        peer.thread.title = "new title".into();
        peer.runtime.state = crate::chat::types::SessionState::ExecutingTools;
        peer.last_activity = std::time::Instant::now() + std::time::Duration::from_secs(1);
    }
    let own = app.chat.sessions.read().await.get("a").cloned().unwrap();
    own.lock().await.runtime.queue_size = 2;
    let frozen = overview(&app, &caller, continuation.clone()).await.unwrap();
    assert_eq!(frozen.rows, second.rows);
    assert_eq!(frozen.next_cursor, second.next_cursor);
    assert_eq!(
        frozen.snapshot_observed_at_ms,
        first.snapshot_observed_at_ms
    );
    assert!(frozen.snapshot_stale);
    assert!(frozen.generated_at_ms >= frozen.snapshot_observed_at_ms);
    let fresh = overview(&app, &caller, request).await.unwrap();
    assert_eq!(fresh.snapshot_id, first.snapshot_id);
    assert!(fresh.seq > first.seq);
    assert!(!fresh.snapshot_stale);
    assert_eq!(fresh.rows[0].title.as_deref(), Some("new title"));
    let retry = overview(&app, &caller, continuation).await.unwrap();
    assert_eq!(retry.rows, second.rows);
    assert_eq!(retry.next_cursor, second.next_cursor);
}

// One attribute: serial_test takes its keys in sorted order, like every other test holding both.
#[serial(coordination_work_overview, runtime_settings)]
#[tokio::test]
async fn denied_titles_paths_counts_and_changes_do_not_affect_visible_pages() {
    use refact_privacy::{PrivacyPolicy, Zone};
    let (app, dir, caller) = fixture().await;
    let secret = dir.path().join("secret");
    std::fs::write(&secret, "private").unwrap();
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        PrivacyPolicy {
            zones: vec![Zone {
                name: "secret".into(),
                patterns: vec![secret.to_string_lossy().into()],
                send_to: vec!["other".into()],
            }],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let private = app.chat.sessions.read().await.get("b").cloned().unwrap();
    crate::file_activity::record_read(Some("b"), &secret, "private", 1, 1, 1, None);
    let first = overview(
        &app,
        &caller,
        WorkOverviewRequest {
            rows: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(first.total, 2);
    assert!(!serde_json::to_string(&first).unwrap().contains("title b"));
    private.lock().await.thread.title = "another private title".into();
    let second = overview(
        &app,
        &caller,
        WorkOverviewRequest {
            rows: Some(1),
            cursor: first.next_cursor,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(second.seq, first.seq);
    let denied = inspect(
        &app,
        &caller,
        InspectRequest {
            selector: InspectSelector::Work {
                work_id: "b".into(),
            },
            cursor: None,
            limit: None,
        },
    )
    .await
    .unwrap_err();
    let absent = inspect(
        &app,
        &caller,
        InspectRequest {
            selector: InspectSelector::Work {
                work_id: "missing".into(),
            },
            cursor: None,
            limit: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(denied.code, absent.code);
    assert_eq!(denied.message, absent.message);
    let files = inspect(
        &app,
        &caller,
        InspectRequest {
            selector: InspectSelector::Files {
                paths: vec!["secret".into()],
            },
            cursor: None,
            limit: Some(1),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(files.code, absent.code);
    assert!(!serde_json::to_string(&files).unwrap().contains("secret"));

    for id in ["a", "c", "d"] {
        app.chat.sessions.write().await.remove(id);
        let id = format!("discovery-cap-visible-{id}");
        let mut session = ChatSession::new(id.clone());
        session.work_project_root = Some(dir.path().into());
        app.chat
            .sessions
            .write()
            .await
            .insert(id, Arc::new(Mutex::new(session)));
    }
    let _settings = crate::tools::settings_guard::SettingsGuard::install(|settings| {
        settings.coordination.max_work_history_rows = 3;
    });
    let request = WorkOverviewRequest {
        rows: Some(1),
        ..Default::default()
    };
    let error = overview(&app, &caller, request.clone()).await.unwrap_err();
    assert_eq!(error.code, "unavailable");
    assert_eq!(
        error.cause,
        Some(super::error::WorkFailureCause::SnapshotRowCapacity)
    );
    let public = serde_json::to_value(&error).unwrap();
    assert_eq!(public["cause"], "snapshot_row_capacity");
    assert!(public["retryable"].as_bool().unwrap());
    assert!(uuid::Uuid::parse_str(public["request_id"].as_str().unwrap()).is_ok());
    assert_eq!(public.as_object().unwrap().len(), 5);
    assert!(error
        .message
        .contains("root scope, states or an authorized path"));
    let c = app
        .chat
        .sessions
        .read()
        .await
        .get("discovery-cap-visible-c")
        .cloned()
        .unwrap();
    c.lock().await.thread.root_chat_id = Some("caller".into());
    private.lock().await.thread.root_chat_id = Some("caller".into());
    let filtered_request = WorkOverviewRequest {
        scope: OverviewScope::Root,
        ..request.clone()
    };
    let filtered = overview(&app, &caller, filtered_request.clone())
        .await
        .unwrap();
    assert_eq!(filtered.total, 1);
    assert_eq!(
        filtered.rows[0].chat_id.as_deref(),
        Some("discovery-cap-visible-c")
    );
    let operator = super::scope::operator_caller(&app).await.unwrap();
    let operator_error = overview(&app, &operator, request.clone())
        .await
        .unwrap_err();
    assert_eq!(operator_error.cause, error.cause);
    assert_eq!(operator_error.message, error.message);
    app.chat.sessions.write().await.remove("b");
    let without_denied = overview(&app, &caller, request.clone()).await.unwrap_err();
    let mut before = serde_json::to_value(&error).unwrap();
    let mut after = serde_json::to_value(&without_denied).unwrap();
    before.as_object_mut().unwrap().remove("request_id");
    after.as_object_mut().unwrap().remove("request_id");
    assert_eq!(before, after);
    for private in [
        "title b",
        "another private title",
        "secret",
        dir.path().to_str().unwrap(),
    ] {
        assert!(!before.to_string().contains(private));
        assert!(!operator_error.to_string().contains(private));
    }
    app.chat
        .sessions
        .write()
        .await
        .remove("discovery-cap-visible-d");
    assert_eq!(
        overview(&app, &operator, request.clone())
            .await
            .unwrap()
            .total,
        2
    );
    let filtered_without_denied = overview(&app, &caller, filtered_request).await.unwrap();
    assert_eq!(filtered_without_denied.total, filtered.total);
    assert_eq!(filtered_without_denied.rows, filtered.rows);
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn changed_destination_invalidates_cursor_and_policy_failure_is_not_empty_success() {
    let (app, _dir, mut caller) = fixture().await;
    let first = overview(
        &app,
        &caller,
        WorkOverviewRequest {
            rows: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    caller.model.as_mut().unwrap().id = "other/model".into();
    let error = overview(
        &app,
        &caller,
        WorkOverviewRequest {
            rows: Some(1),
            cursor: first.next_cursor,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "invalid_cursor");
    app.gcx.privacy_policy_load.write().unwrap().error = Some("cannot read private config".into());
    let error = overview(&app, &caller, WorkOverviewRequest::default())
        .await
        .unwrap_err();
    assert_eq!(error.code, "policy_unavailable");
    assert_eq!(
        error.cause,
        Some(super::error::WorkFailureCause::PolicyUnavailable)
    );
    assert!(error
        .message
        .contains("restore a valid policy and model selection"));
    assert!(!error.to_string().contains("private config"));
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn inspection_freezes_detail_and_file_matches() {
    let (app, dir, caller) = fixture().await;
    let a = app.chat.sessions.read().await.get("a").cloned().unwrap();
    let b = app.chat.sessions.read().await.get("b").cloned().unwrap();
    let c = app.chat.sessions.read().await.get("c").cloned().unwrap();
    b.lock().await.thread.parent_id = Some("a".into());
    c.lock().await.thread.parent_id = Some("a".into());
    let request = InspectRequest {
        selector: InspectSelector::Work {
            work_id: "a".into(),
        },
        cursor: None,
        limit: Some(1),
    };
    let first = inspect(&app, &caller, request.clone()).await.unwrap();
    a.lock().await.thread.title = "changed parent".into();
    let next = inspect(
        &app,
        &caller,
        InspectRequest {
            cursor: first.page.next_cursor.clone(),
            ..request.clone()
        },
    )
    .await
    .unwrap();
    assert_eq!(next.row, first.row);
    assert!(next.page.snapshot_stale);
    assert_ne!(next.page.rows[0].key, first.page.rows[0].key);
    assert_eq!(
        inspect(&app, &caller, request)
            .await
            .unwrap()
            .row
            .unwrap()
            .title
            .as_deref(),
        Some("changed parent")
    );
    let path = dir.path().join("read.rs");
    std::fs::write(&path, "source").unwrap();
    for id in ["a", "b"] {
        crate::file_activity::record_read(Some(id), &path, "source", 1, 1, 1, None);
    }
    let request = InspectRequest {
        selector: InspectSelector::Files {
            paths: vec!["read.rs".into()],
        },
        cursor: None,
        limit: Some(1),
    };
    let files = inspect(&app, &caller, request.clone()).await.unwrap();
    crate::file_activity::record_read(Some("c"), &path, "source", 1, 1, 1, None);
    let next = inspect(
        &app,
        &caller,
        InspectRequest {
            cursor: files.page.next_cursor.clone(),
            ..request
        },
    )
    .await
    .unwrap();
    assert_eq!(next.page.total, 2);
    assert!(next.page.snapshot_stale);
    assert_ne!(next.page.rows[0].chat_id.as_deref(), Some("c"));
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn board_model_disclosure_preserves_tracked_writer_updates() {
    let (app, _dir, caller) = fixture().await;
    let task = crate::tasks::storage::create_task(app.gcx.clone(), "Task")
        .await
        .unwrap();
    let board = super::board_rows::tests::board();
    crate::file_activity::TOOL_ACTOR
        .scope(
            "a".into(),
            crate::tasks::storage::save_board_checked(app.gcx.clone(), &task.id, 0, &board),
        )
        .await
        .unwrap();
    let visible = overview(&app, &caller, WorkOverviewRequest::default())
        .await
        .unwrap();
    let row = visible
        .rows
        .iter()
        .find(|row| row.chat_id.as_deref() == Some("agent-a"))
        .unwrap();
    assert!(row.provenance_complete);
    let child = format!("board-provenance-{}", uuid::Uuid::new_v4());
    crate::tasks::admission::reserve(&app, &child, "project", "root", 0)
        .await
        .unwrap();
    let gcx = app.gcx.clone();
    let task_id = task.id.clone();
    let (sent, received) = tokio::sync::oneshot::channel();
    crate::file_activity::TOOL_ACTOR
        .scope(
            "a".into(),
            crate::tasks::admission::spawn_tracked(&child, async move {
                let result = crate::tasks::storage::update_board_atomic(gcx, &task_id, |board| {
                    board.cards[0].column = "done".into();
                    Ok(())
                })
                .await;
                let _ = sent.send(result);
            }),
        )
        .await
        .unwrap();
    received.await.unwrap().unwrap();
    crate::tasks::admission::end(&child).await;
    crate::tasks::admission::shutdown(&app).await;
    let continued = inspect(
        &app,
        &caller,
        InspectRequest {
            selector: InspectSelector::Work {
                work_id: "agent-a".into(),
            },
            cursor: None,
            limit: None,
        },
    )
    .await
    .unwrap()
    .row
    .unwrap();
    assert!(continued.provenance_complete);
    assert_eq!(continued.state, WorkStateTag::Completed);
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn catalog_does_not_memoize_inventory_with_a_reload_pending() {
    if crate::coordination::catalog_cache::run_with_isolated_catalog().await {
        return;
    }
    use super::board_index::AFTER_BOOTSTRAP_LOAD;
    use super::catalog_cache::neutral;

    let (app, dir, caller) = fixture().await;
    let task = dir.path().join(".refact/tasks/task-reload");
    let path = task.join("board.yaml");
    std::fs::create_dir_all(&task).unwrap();
    let mut board = super::board_rows::tests::board();
    board.cards[0].title = "Committed board".into();
    std::fs::write(&path, serde_yaml::to_string(&board).unwrap()).unwrap();
    assert_eq!(app.work_boards.rows(dir.path()).await.0.len(), 1);
    board.cards[0].title = "Reloaded board".into();
    std::fs::write(path, serde_yaml::to_string(&board).unwrap()).unwrap();
    app.work_boards.mark_for_reload(dir.path(), Some(&task));
    let index = app.work_boards.clone();
    let root = dir.path().to_path_buf();
    let partial = AFTER_BOOTSTRAP_LOAD
        .scope(
            Box::new(move || index.mark_for_reload(&root, Some(&task))),
            neutral(&app, &caller),
        )
        .await
        .unwrap();
    assert!(partial.board_index_degraded);
    assert!(partial.all_rows().iter().any(|row| {
        row.title.as_deref() == Some("Committed board")
            && row.metadata.freshness == Freshness::Stale
    }));

    assert!(!super::catalog_cache::has_cached_catalog(&app, &caller).await);
    // No intervening marks: a cached partial would suppress the next reload.
    let fresh = neutral(&app, &caller).await.unwrap();
    assert!(!fresh.board_index_degraded);
    assert!(fresh
        .all_rows()
        .iter()
        .any(|row| row.title.as_deref() == Some("Reloaded board")));
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn k9_model_inventory_reports_pending_without_details() {
    use super::board_index::AFTER_BOOTSTRAP_LOAD;

    let (app, dir, caller) = fixture().await;
    let task = dir.path().join(".refact/tasks/private-task-name");
    std::fs::create_dir_all(&task).unwrap();
    std::fs::write(
        task.join("board.yaml"),
        serde_yaml::to_string(&super::board_rows::tests::board()).unwrap(),
    )
    .unwrap();
    assert_eq!(app.work_boards.rows(dir.path()).await.0.len(), 1);
    app.work_boards.mark_for_reload(dir.path(), Some(&task));
    let index = app.work_boards.clone();
    let root = dir.path().to_path_buf();
    let result = AFTER_BOOTSTRAP_LOAD
        .scope(
            Box::new(move || index.mark_for_reload(&root, Some(&task))),
            overview(&app, &caller, WorkOverviewRequest::default()),
        )
        .await
        .unwrap();
    assert_eq!(result.degraded, ["inventory incomplete"]);
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn inspection_keeps_operator_degradation_but_models_cannot_probe_hidden_source_failures() {
    let (app, dir, mut caller) = fixture().await;
    let task_dir = dir.path().join(".refact/tasks/task-corrupt");
    tokio::fs::create_dir_all(&task_dir).await.unwrap();
    tokio::fs::write(task_dir.join("board.yaml"), "invalid: [yaml")
        .await
        .unwrap();
    let request = InspectRequest {
        selector: InspectSelector::ProjectWorktrees {},
        cursor: None,
        limit: None,
    };
    let hidden = inspect(&app, &caller, request.clone()).await.unwrap();
    assert!(hidden.page.degraded.is_empty());
    caller.model = None;
    let operator = inspect(&app, &caller, request.clone()).await.unwrap();
    assert!(operator
        .page
        .degraded
        .iter()
        .any(|source| source == "board index unavailable"));
    app.gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clear();
    let operator_error = inspect(&app, &caller, request.clone()).await.unwrap_err();
    caller.model = Some(crate::caps::BaseModelRecord {
        id: "trusted/model".into(),
        ..Default::default()
    });
    let model_error = inspect(&app, &caller, request.clone()).await.unwrap_err();
    assert_eq!(
        operator_error.cause,
        Some(super::error::WorkFailureCause::ScopedSourceUnavailable)
    );
    assert_eq!(
        model_error.cause,
        Some(super::error::WorkFailureCause::ProjectionUnavailable)
    );
    assert!(operator_error
        .message
        .contains("project is still open and accessible"));
    assert!(model_error.message.contains("narrow scope or filters"));
    let public = serde_json::to_value(&model_error).unwrap();
    assert_eq!(public["cause"], "projection_unavailable");
    assert_eq!(public.as_object().unwrap().len(), 5);
    for private in ["task-corrupt", "board.yaml", dir.path().to_str().unwrap()] {
        assert!(!operator_error.to_string().contains(private));
        assert!(!model_error.to_string().contains(private));
    }
    tokio::fs::remove_file(task_dir.join("board.yaml"))
        .await
        .unwrap();
    let absent = inspect(&app, &caller, request).await.unwrap_err();
    assert_eq!(absent.cause, model_error.cause);
    assert_eq!(absent.code, model_error.code);
    assert_eq!(absent.message, model_error.message);
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn direct_inventory_cursor_uses_frozen_order_and_revalidates_scope() {
    let (app, _dir, caller) = fixture().await;
    app.chat.sessions.write().await.remove("c");
    let privacy = crate::privacy::classification_cache::privacy_key(&app.gcx).unwrap();
    let (catalog, disclosure) = visible_projection(&app, &caller).await.unwrap();
    let token = inventory_cursor_from_projection(&app, &caller, catalog, &disclosure, &privacy)
        .await
        .unwrap();
    assert_eq!(app.work_views.page_selections(), 0);
    let request = WorkOverviewRequest::default();
    let direct = overview(
        &app,
        &caller,
        WorkOverviewRequest {
            cursor: Some(token.clone()),
            ..request.clone()
        },
    )
    .await
    .unwrap();
    let ordinary = overview(&app, &caller, request.clone()).await.unwrap();
    assert_eq!(direct.rows, ordinary.rows);
    assert_eq!(direct.returned, 2);
    assert_eq!(direct.total, 2);
    assert_eq!(direct.next_cursor, ordinary.next_cursor);
    assert!(direct.next_cursor.is_none());
    let id = direct.rows[0].chat_id.as_ref().unwrap();
    app.chat.sessions.write().await.remove(id);
    let error = overview(
        &app,
        &caller,
        WorkOverviewRequest {
            cursor: Some(token),
            ..request
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "cursor_expired");
}

#[serial(coordination_work_overview)]
#[tokio::test]
async fn direct_inventory_cursor_refuses_changed_projection_privacy_receipt() {
    let (app, dir, caller) = fixture().await;
    let privacy = crate::privacy::classification_cache::privacy_key(&app.gcx).unwrap();
    let (catalog, disclosure) = visible_projection(&app, &caller).await.unwrap();
    let other = dir.path().join("other-workspace");
    std::fs::create_dir(&other).unwrap();
    app.gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .push(other);
    let error = inventory_cursor_from_projection(&app, &caller, catalog, &disclosure, &privacy)
        .await
        .unwrap_err();
    assert_eq!(error.code, "policy_unavailable");
    assert_eq!(app.work_views.page_selections(), 0);
}

#[serial(runtime_settings)]
#[tokio::test]
async fn collisions_explain_matches_across_live_goal_and_mail_work() {
    use refact_work_core::WorkKey;
    let (app, dir, caller) = fixture().await;
    let (store, access) = crate::chat::goal_retention::open_store(dir.path())
        .await
        .unwrap();
    let source = dir.path().join("src/billing.rs");
    store
        .retain_unassigned_goal_work(
            &access,
            &WorkKey::goal("finished:goal-1"),
            "finished",
            serde_json::json!({
                "goal": {"content": "Keep the invoice rounding contract stable", "status": "completed", "criteria": []},
                "source_paths": [source],
            }),
        )
        .await
        .unwrap();
    store
        .retain_unassigned_goal_work(
            &access,
            &WorkKey::goal("other:goal-2"),
            "other",
            serde_json::json!({"goal": {"content": "Unrelated docs cleanup", "status": "paused", "criteria": []}}),
        )
        .await
        .unwrap();
    crate::chat::mail::create(
        &dunce::canonicalize(dir.path()).unwrap(),
        crate::chat::mail::MailKind::Request,
        "a",
        "b",
        "please double-check invoice rounding",
        None,
    )
    .await
    .unwrap();
    let request = InspectRequest {
        selector: InspectSelector::Collisions {
            paths: vec![source.to_string_lossy().into_owned()],
            symbols: Vec::new(),
            terms: vec!["invoice rounding".into()],
        },
        cursor: None,
        limit: None,
    };
    let result = serde_json::to_value(inspect(&app, &caller, request).await.unwrap()).unwrap();
    let matches = result["collisions"].as_array().unwrap();
    let goal_term = matches
        .iter()
        .find(|row| row["work"] == "goal:finished:goal-1" && row["kind"] == "term")
        .unwrap();
    assert_eq!(goal_term["source"], "goal_work");
    assert_eq!(goal_term["status"], "completed");
    assert!(goal_term["revision"]
        .as_str()
        .unwrap()
        .starts_with("custody "));
    assert!(matches
        .iter()
        .any(|row| row["work"] == "goal:finished:goal-1" && row["kind"] == "path"));
    assert!(
        !matches.iter().any(|row| row["source"] == "mail"),
        "mail between other chats is not visible to an unrelated caller"
    );
    assert!(!matches.iter().any(|row| row["work"] == "goal:other:goal-2"));
    assert_eq!(result["collision_coverage"]["goal_work"], "complete");
    assert_eq!(result["collision_coverage"]["mail"], "complete");
    assert_eq!(result["collision_coverage"]["symbols"], "not_requested");
    assert!(
        !result
            .to_string()
            .contains("Keep the invoice rounding contract stable"),
        "goal text is not disclosed"
    );
    let participant = WorkCaller {
        principal: "chat:a".into(),
        ..caller.clone()
    };
    let mail_request = InspectRequest {
        selector: InspectSelector::Collisions {
            paths: Vec::new(),
            symbols: Vec::new(),
            terms: vec!["invoice rounding".into()],
        },
        cursor: None,
        limit: None,
    };
    let seen =
        serde_json::to_value(inspect(&app, &participant, mail_request).await.unwrap()).unwrap();
    assert!(
        seen["collisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["source"] == "mail" && row["kind"] == "term"),
        "the sender sees its own request"
    );
    assert_eq!(
        result["collision_coverage"]["withheld"].as_u64().unwrap(),
        seen["collision_coverage"]["withheld"].as_u64().unwrap() + 1,
        "mail hidden from a caller is counted as withheld, so no match is not mistaken for no mail"
    );
    let empty = InspectRequest {
        selector: InspectSelector::Collisions {
            paths: Vec::new(),
            symbols: Vec::new(),
            terms: Vec::new(),
        },
        cursor: None,
        limit: None,
    };
    assert!(inspect(&app, &caller, empty).await.is_err());
}
