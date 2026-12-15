//! Supervised-spawn tests that launch through the background-agent runtime, relocated from
//! `supervision::authority::tests`.

use crate::supervision::authority::invalidate;
use crate::supervision::authority::test_fixtures::spawn_fixture;

#[tokio::test]
async fn revoked_spawn_never_creates_registry_record_or_provider_work() {
    let (guard, request) = spawn_fixture();
    let app =
        crate::app_state::AppState::from_gcx(crate::global_context::tests::make_test_gcx().await)
            .await;
    invalidate(guard.mandate_id()).unwrap();
    assert!(
        crate::agents::spawn::spawn_background_agent(app.clone(), request)
            .await
            .is_err()
    );
    assert!(app.agents.list_all().await.is_empty());
    assert!(app.chat.sessions.read().await.is_empty());
}

#[serial_test::serial(test_runner)]
#[tokio::test]
async fn guarded_native_goal_is_installed_before_fake_provider_and_revoke_stops_it() {
    let (guard, request) = spawn_fixture();
    let expected = request.goal.clone().unwrap();
    // Every launch now resolves and canonicalizes an active project through
    // `validate_launch_request`, so a supervised spawn needs a real workspace
    // root the way the edit-scope test above already provides one.
    let workspace = tempfile::tempdir().unwrap();
    let workspace_root = dunce::canonicalize(workspace.path()).unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace_root.clone()];
    crate::yaml_configs::customization_registry::tests::commit_project_registry(
        &gcx,
        &workspace_root,
    )
    .await;
    {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "test-model".into(),
            std::sync::Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "test-model".into(),
                    ..Default::default()
                },
                supports_agent: true,
                supports_tools: true,
                ..Default::default()
            }),
        );
        crate::global_context::tests::install_stamped_caps(
            &gcx,
            std::sync::Arc::new(caps),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .await;
    }
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let mut parent = crate::chat::types::ChatSession::new(request.parent_chat_id.clone());
    parent.work_project_root = Some(workspace_root);
    parent.thread.model = request.model.clone();
    parent.thread.mode = "agent".into();
    parent.active_command.allowed_tools = guard.tools().to_vec();
    app.chat.sessions.write().await.insert(
        request.parent_chat_id.clone(),
        std::sync::Arc::new(tokio::sync::Mutex::new(parent)),
    );
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let useful = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let runner_entered = entered.clone();
    let runner_release = release.clone();
    let runner_useful = useful.clone();
    let _runner = crate::agents::spawn::install_test_runner(std::sync::Arc::new(
        move |gcx, messages, config| {
            let entered = runner_entered.clone();
            let release = runner_release.clone();
            let useful = runner_useful.clone();
            let expected = expected.clone();
            Box::pin(async move {
                let app = crate::app_state::AppState::from_gcx(gcx).await;
                let snapshot = app
                    .chat
                    .facade
                    .session_snapshot(config.chat_id.as_deref().unwrap())
                    .await?;
                let goal = snapshot.goal.unwrap();
                assert_eq!(goal.version, 1);
                assert_eq!(goal.content, expected.content);
                assert_eq!(goal.criteria, expected.criteria);
                assert_eq!(Some(goal.budget), expected.budget);
                assert_eq!(snapshot.thread.model, "test-model");
                assert!(!config.final_step_force_answer);
                assert!(!config.auto_approve_editing_tools);
                assert!(!config.auto_approve_dangerous_commands);
                assert!(
                    matches!(&config.tools, crate::subchat::ToolsPolicy::Supervised { tools, .. } if tools == &vec!["cat".to_string(), "tree".to_string()])
                );
                entered.notify_one();
                release.notified().await;
                useful.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(crate::subchat::SubchatResult {
                    messages,
                    metering: serde_json::Map::new(),
                    chat_id: config.chat_id,
                    aborted: false,
                })
            })
        },
    ));
    let mut handle = crate::agents::spawn::spawn_background_agent(app, request)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::select! {
            _ = entered.notified() => {}
            result = &mut handle.completion_rx => {
                panic!("supervised child stopped before provider entry: {result:?}");
            }
        }
    })
    .await
    .expect("supervised child did not reach provider entry");
    invalidate(guard.mandate_id()).unwrap();
    release.notify_one();
    let record = tokio::time::timeout(std::time::Duration::from_secs(5), handle.completion_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.status,
        crate::agents::types::BgAgentStatus::Cancelled
    );
    assert!(!useful.load(std::sync::atomic::Ordering::SeqCst));
}
