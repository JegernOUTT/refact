use std::sync::Arc;
use tokio::sync::Mutex;
use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use super::capsule::{prepare_work_context, CapsuleState};

async fn fixture() -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
    let cache_dir = dir.path().join("cache");
    let source = dunce::canonicalize(dir.path()).unwrap();
    let project_hash = refact_worktrees::service::project_hash_for_path(&source);
    let registry_dir = cache_dir.join("worktrees").join(&project_hash);
    std::fs::create_dir_all(&registry_dir).unwrap();
    let mut mappings = Vec::new();
    for index in 0..50 {
        let id = format!("mapping-{index}");
        let root = registry_dir.join(&id);
        std::fs::create_dir_all(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        mappings.push(refact_worktrees::types::WorktreeRegistryRecord {
            creator_chat_id: None,
            meta: refact_worktrees::types::WorktreeMeta {
                id,
                kind: "chat".into(),
                root,
                source_workspace_root: source.clone(),
                repo_root: source.clone(),
                branch: Some(format!("bench-{index}")),
                base_branch: Some("main".into()),
                base_commit: None,
                task_id: None,
                card_id: None,
                agent_id: None,
                enforce: false,
            },
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            last_seen_at: None,
            references: Vec::new(),
            last_known_status: None,
        });
    }
    let registry = refact_worktrees::types::WorktreeRegistry {
        schema_version: 1,
        source_workspace_root: source,
        project_hash,
        records: mappings,
    };
    std::fs::write(
        registry_dir.join("index.json"),
        serde_json::to_vec(&registry).unwrap(),
    )
    .unwrap();
    let gcx =
        crate::global_context::tests::make_test_gcx_with_dirs(cache_dir, dir.path().join("config"))
            .await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        "trusted/model".into(),
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: "trusted/model".into(),
                n_ctx: 200_000,
                ..Default::default()
            },
            supports_tools: true,
            supports_agent: true,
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
    let app = AppState::from_gcx(gcx).await;
    let mut caller = ChatSession::new("load-caller".into());
    caller.thread.model = "trusted/model".into();
    caller.thread.mode = "agent".into();
    caller.work_project_root = Some(dir.path().into());
    app.chat
        .sessions
        .write()
        .await
        .insert("load-caller".into(), Arc::new(Mutex::new(caller)));
    (app, dir)
}

#[serial_test::serial(runtime_settings)]
#[tokio::test]
#[ignore = "opt-in realistic provenance scale validation benchmark"]
async fn realistic_work_projection_scale() {
    let (app, dir) = fixture().await;
    let policy = refact_privacy::PrivacyPolicy {
        zones: (0..20)
            .map(|i| refact_privacy::Zone {
                name: format!("zone-{i}"),
                patterns: vec![dir
                    .path()
                    .join(format!("z{i}-*"))
                    .to_string_lossy()
                    .into_owned()],
                send_to: vec!["trusted".into()],
            })
            .collect(),
        ..Default::default()
    };
    app.gcx.privacy_policy_load.write().unwrap().policy = Arc::new(policy);
    assert_eq!(
        crate::files_correction::registered_worktree_path_mappings(&app.gcx.cache_dir).len(),
        50
    );
    for count in [100usize, 500] {
        let started = std::time::Instant::now();
        for index in 0..count {
            let mut peer = ChatSession::new(format!("load-{count}-{index}"));
            peer.work_project_root = Some(dir.path().into());
            for n in 0..10 {
                let zone = n % 20;
                let path = dir.path().join(format!("z{zone}-{index}-{n}.rs"));
                std::fs::write(&path, "synthetic source\n").unwrap();
                crate::file_activity::record_read(
                    Some(&peer.chat_id),
                    &path,
                    "synthetic source",
                    1,
                    1,
                    1,
                    None,
                );
            }
            app.chat
                .sessions
                .write()
                .await
                .insert(format!("load-{count}-{index}"), Arc::new(Mutex::new(peer)));
        }
        let build_start = std::time::Instant::now();
        let mut capsule_state = CapsuleState::default();
        let message =
            prepare_work_context(&app, &mut capsule_state, "load-caller", "trusted/model")
                .await
                .expect("capsule generated");
        let build = build_start.elapsed();
        let capsule_state_after_build = capsule_state.clone();
        let warm_start = std::time::Instant::now();
        let warm =
            prepare_work_context(&app, &mut capsule_state, "load-caller", "trusted/model").await;
        let warm_unchanged_capsule = warm_start.elapsed();
        assert!(
            warm.is_none(),
            "unchanged capsule input must not generate a capsule"
        );
        assert_eq!(capsule_state, capsule_state_after_build);
        let text = message.content.content_text_only();
        let cursor = text
            .split("work_overview(cursor=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("recoverable overview cursor");
        let caller = super::scope::model_caller(&app, "load-caller", "trusted/model")
            .await
            .unwrap();
        let page_start = std::time::Instant::now();
        let page = super::service::overview(
            &app,
            &caller,
            super::types::WorkOverviewRequest {
                cursor: Some(cursor.into()),
                ..Default::default()
            },
        )
        .await
        .expect("overview must accept recoverable cursor");
        let page_time = page_start.elapsed();
        assert!(!page.rows.is_empty());
        assert!(
            page.next_cursor.is_some(),
            "large inventory must continue beyond one page"
        );
        assert!(page.rows.iter().all(|row| row.provenance_complete));
        let setup = build_start.duration_since(started);
        eprintln!("realistic_load rows={count} policy_zones=20 worktree_mappings=50 records_per_row=10 record_inputs={} page_rows={} setup_ms={} capsule_ms={} warm_unchanged_capsule_ms={} overview_ms={} result=success", count * 10, page.rows.len(), setup.as_millis(), build.as_millis(), warm_unchanged_capsule.as_millis(), page_time.as_millis());
        app.chat
            .sessions
            .write()
            .await
            .retain(|id, _| id == "load-caller");
    }
}
