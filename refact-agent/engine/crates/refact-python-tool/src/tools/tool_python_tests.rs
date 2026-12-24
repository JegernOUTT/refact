use super::*;
pub(crate) use refact_lsp::tools::tool_python::tests::{call, warm_malformed_workspace};

// Core's Python fixtures, with this crate's runtime and the builtin tools installed first.
pub(crate) async fn fixture() -> (tempfile::TempDir, AppState, Arc<AMutex<AtCommandsContext>>) {
    crate::install_for_tests();
    refact_lsp::tools::tool_python::tests::fixture().await
}
async fn fixture_with_secrets_file(
    secrets_file: Option<&str>,
) -> (tempfile::TempDir, AppState, Arc<AMutex<AtCommandsContext>>) {
    crate::install_for_tests();
    refact_lsp::tools::tool_python::tests::fixture_with_secrets_file(secrets_file).await
}
async fn fixture_in(
    dir: tempfile::TempDir,
    cache: std::path::PathBuf,
    secrets_file: Option<&str>,
) -> (tempfile::TempDir, AppState, Arc<AMutex<AtCommandsContext>>) {
    crate::install_for_tests();
    refact_lsp::tools::tool_python::tests::fixture_in(dir, cache, secrets_file).await
}
pub(crate) async fn execute(
    app: AppState,
    calls: &[crate::call_validation::ChatToolCall],
) -> Vec<ChatMessage> {
    crate::install_for_tests();
    refact_lsp::tools::tool_python::tests::execute(app, calls).await
}
#[tokio::test]
async fn a_dropped_run_keeps_its_turn_until_nested_cleanup_finishes() {
    let (_dir, app, _) = fixture().await;
    let chat = "python-test";
    let registry = &app.python_tool.registry;
    let first = registry.reserve_turn(chat, "one").acquire().await.unwrap();
    let mut second = Box::pin(registry.reserve_turn(chat, "two").acquire());
    assert!(futures::poll!(&mut second).is_pending());
    let (started, ready) = tokio::sync::oneshot::channel();
    let (finish, release) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        started.send(()).unwrap();
        release.await.unwrap();
        crate::python_tool::NestedOutcome {
            result: unknown_call_result(1),
            record: serde_json::from_value(json!({"seq":1,"call_id":"call","tool":"desktop","args_preview":"","summary":"cancelled","status":"cancelled","started_at_ms":0,"approval":"not_needed","diffs":[]})).unwrap(),
            stop_run: true, images: vec![], pending_reads: vec![], browser_project: None,
        }
    });
    ready.await.unwrap();
    app.runtime
        .automation
        .progress(chat, "run", &json!({"label":"test"}))
        .unwrap();
    let feeds = &app.runtime.feeds;
    let channel = feeds
        .execute(&app, chat, "run", "channel", json!({"name":"reports"}))
        .await
        .unwrap();
    feeds
        .execute(
            &app,
            chat,
            "run",
            "subscribe",
            json!({"sources":[channel["descriptor"]],"model":"wake","max_events":1}),
        )
        .await
        .unwrap();
    feeds
        .execute(
            &app,
            chat,
            "run",
            "emit",
            json!({"channel":"reports", "summary":"abandoned"}),
        )
        .await
        .unwrap();
    assert_eq!(feeds.list_json(chat, 0, false)[0]["wake_held"], 1);
    let resources = RunResources {
        app: app.clone(),
        chat: chat.into(),
        run: "run".into(),
        lease: Some(first),
        open: true,
        pending: HashMap::from([(1, task)]),
    };
    drop(resources);
    assert!(futures::poll!(&mut second).is_pending());
    finish.send(()).unwrap();
    let _second = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap();
    assert!(app.runtime.automation.snapshot(chat).is_none());
    let status = &feeds.list_json(chat, 0, false)[0];
    assert_eq!(status["wake_held"], 0);
    assert_eq!(status["wake_requested"], 0);
    assert!(refact_lsp::feeds::delivery::runner_context(&app, chat).is_empty());
    feeds.end_chat(chat);
}

#[tokio::test]
async fn durable_python_progress_never_reaches_a_stopped_or_replacement_session() {
    use crate::chat::goal_execution::GoalExecution;
    use crate::chat::types::ChatSession;
    use refact_chat_api::{PythonRunLiveStatus, PythonRunSnapshot};
    use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
    use refact_chat_api::PythonRunUpdate;
    use refact_work_core::store::{CoordinationStore, records::now_ms};
    use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};

    let (_dir, app, _ccx) = fixture().await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    session
        .lock()
        .await
        .runtime
        .python_runs
        .push(PythonRunSnapshot {
            tool_call_id: "call".into(),
            run_id: "run".into(),
            status: PythonRunLiveStatus::Running,
            started_at_ms: 1,
            calls: vec![],
            stdout_tail: String::new(),
            displays: vec![],
        });
    let settings = CoordinationSettings::default();
    let store = Arc::new(CoordinationStore::open_in_memory(&settings).await.unwrap());
    let access = store.authorize(ProjectKey::new("python-progress"));
    let key = WorkKey::goal("python-progress");
    let goal = store
        .import_goal_work(&access, &key, "python-test", json!({"status":"active"}))
        .await
        .unwrap();
    let leases = Arc::new(
        LeaseManager::new(store.clone(), access.clone(), "python-engine", &settings).unwrap(),
    );
    let (mut intent, authority) =
        LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, "python-test")
            .await
            .unwrap();
    intent.dispatched(now_ms()).await.unwrap();
    intent.acknowledged(now_ms()).await.unwrap();
    let pin = {
        let live = session.lock().await;
        Arc::new(GoalExecution::capture(authority, &session, &live).unwrap())
    };
    let (updates, _) = tokio::sync::mpsc::unbounded_channel();
    let progress = Progress {
        app: app.clone(),
        chat: "python-test".into(),
        call: "call".into(),
        run: "run".into(),
        goal_execution: Some(pin.clone()),
        calls: Mutex::default(),
        changed_files: Mutex::new(indexmap::IndexSet::new()),
        updates,
    };
    progress
        .update(PythonRunUpdate::Stdout {
            text: "before".into(),
        })
        .await;
    assert_eq!(
        session.lock().await.runtime.python_runs[0].stdout_tail,
        "before"
    );

    let replacement = Arc::new(AMutex::new(ChatSession::new("python-test".into())));
    replacement
        .lock()
        .await
        .runtime
        .python_runs
        .push(PythonRunSnapshot {
            tool_call_id: "call".into(),
            run_id: "run".into(),
            status: PythonRunLiveStatus::Running,
            started_at_ms: 2,
            calls: vec![],
            stdout_tail: String::new(),
            displays: vec![],
        });
    app.chat
        .sessions
        .write()
        .await
        .insert("python-test".into(), replacement.clone());
    progress
        .update(PythonRunUpdate::Stdout {
            text: "replacement".into(),
        })
        .await;
    assert!(replacement.lock().await.runtime.python_runs[0]
        .stdout_tail
        .is_empty());

    let mut cleanup = RunCleanup {
        app: app.clone(),
        chat: "python-test".into(),
        call: "call".into(),
        run: "run".into(),
        goal_execution: Some(pin.clone()),
        armed: true,
    };
    cleanup.finish().await;
    assert_eq!(replacement.lock().await.runtime.python_runs.len(), 1);
    assert_eq!(session.lock().await.runtime.python_runs.len(), 1);

    app.chat
        .sessions
        .write()
        .await
        .insert("python-test".into(), session.clone());
    session.lock().await.begin_execution_origin();
    let mut rotated_cleanup = RunCleanup {
        app: app.clone(),
        chat: "python-test".into(),
        call: "call".into(),
        run: "run".into(),
        goal_execution: Some(pin),
        armed: true,
    };
    rotated_cleanup.finish().await;
    assert_eq!(session.lock().await.runtime.python_runs.len(), 1);

    store
        .stop_goal_work_guarded(
            &access,
            &key,
            goal.revision,
            "python-test",
            json!({"status":"stopped"}),
            (),
        )
        .await
        .unwrap();
    intent.terminal(now_ms()).await.unwrap();
}

async fn settings_notices(session: &AMutex<crate::chat::types::ChatSession>) -> usize {
    let live = session.lock().await;
    live.messages
        .iter()
        .chain(live.post_tool_side_effects.iter())
        .filter(|message| crate::chat::recovery::is_settings_notice(message))
        .count()
}

#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn a_durable_python_run_lands_its_settings_notice_only_while_its_attempt_holds_the_chat() {
    use crate::chat::goal_execution::GoalExecution;
    use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
    use refact_work_core::store::{CoordinationStore, records::now_ms};
    use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};

    let (dir, app, ccx) = fixture().await;
    // A malformed edit after a valid read must notify only the owning durable attempt.
    let file = dir.path().join("project/.refact/coordination.yaml");
    std::fs::write(&file, "python_tool_enabled: false\n").unwrap();
    crate::runtime_settings::python_coordination_for_project(&dir.path().join("project"))
        .await
        .unwrap();
    std::fs::write(&file, "python_tool_enabled: maybe\n").unwrap();
    let session = app.chat.sessions.read().await["python-test"].clone();
    let settings = CoordinationSettings::default();
    let store = Arc::new(CoordinationStore::open_in_memory(&settings).await.unwrap());
    let access = store.authorize(ProjectKey::new("python-notice"));
    let key = WorkKey::goal("python-notice");
    let goal = store
        .import_goal_work(&access, &key, "python-test", json!({"status":"active"}))
        .await
        .unwrap();
    let leases = Arc::new(
        LeaseManager::new(store.clone(), access.clone(), "python-engine", &settings).unwrap(),
    );
    let (mut intent, authority) =
        LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, "python-test")
            .await
            .unwrap();
    intent.dispatched(now_ms()).await.unwrap();
    intent.acknowledged(now_ms()).await.unwrap();
    let catalog = app
        .tool_registry
        .acquire_tool_catalog("agent", Some("model"), None)
        .await;
    // `true`: the chat began another execution after the attempt captured it; the notice's
    // turn owner is unchanged, so only the attempt's authority keeps it out.
    for moved_on in [true, false] {
        let attempt = {
            let live = session.lock().await;
            Arc::new(GoalExecution::capture(authority.clone(), &session, &live).unwrap())
        };
        if moved_on {
            session.lock().await.begin_execution_origin();
        }
        let invocation = Invocation {
            app: app.clone(),
            catalog: catalog.clone(),
            pool: None,
            mode: "agent".into(),
            model: Some("model".into()),
            foreground: true,
            goal_execution: Some(attempt),
        };
        let outcome = INVOCATION
            .scope(
                invocation,
                ToolPython::default().tool_execute(
                    ccx.clone(),
                    &format!("durable-{moved_on}"),
                    &HashMap::from([("code".into(), json!("1"))]),
                ),
            )
            .await;
        if moved_on {
            assert!(outcome.err().unwrap().contains("lost authority"));
        } else {
            let (_, messages) = outcome.unwrap();
            assert!(
                matches!(messages.as_slice(), [ContextEnum::ChatMessage(m)] if m.tool_failed == Some(false))
            );
        }
        assert_eq!(
            settings_notices(&session).await,
            usize::from(!moved_on),
            "the attempt moved on: {moved_on}"
        );
    }
    store
        .stop_goal_work_guarded(
            &access,
            &key,
            goal.revision,
            "python-test",
            json!({"status":"stopped"}),
            (),
        )
        .await
        .unwrap();
    intent.terminal(now_ms()).await.unwrap();
}

/// Only a secondary read encounters the malformed file. The outer gate and all unrelated
/// reads succeed, so neither a notice from the outer gate nor a later read can mask a loss.
#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn r10_secondary_python_settings_reads_notify_the_owning_turn_once() {
    use crate::runtime_settings::{project_coordination_path, COORDINATION_BEFORE_READ_GATE};
    use tokio::sync::Notify;
    // Outer gate, workspace quota, registry workspace quota, registry settings.
    // The last case exercises dedup when several secondary reads report the same fallback.
    for bad_reads in [2..=2, 4..=4, 2..=4] {
        let (dir, app, ccx) = fixture().await;
        let path = project_coordination_path(&dir.path().join("project"));
        let session = app.chat.sessions.read().await["python-test"].clone();
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let call = COORDINATION_BEFORE_READ_GATE.scope(
            (entered.clone(), release.clone()),
            run_live(ccx, "1 + 2", false),
        );
        tokio::pin!(call);
        let mut reads = 0;
        let message = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    message = &mut call => break message,
                    () = entered.notified() => {
                        reads += 1;
                        let yaml = if bad_reads.contains(&reads) {
                            "python_tool_enabled: [\n"
                        } else {
                            "python_tool_enabled: true\n"
                        };
                        tokio::fs::write(&path, yaml).await.unwrap();
                        release.notify_one();
                    }
                }
            }
        })
        .await
        .expect("Python call did not complete");
        assert_eq!(message.tool_failed, Some(false), "{message:?}");
        assert!(reads >= *bad_reads.end(), "secondary read did not run");
        assert_eq!(
            settings_notices(&session).await,
            1,
            "bad reads {bad_reads:?}"
        );
    }
}

#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn r11_non_turn_workspace_readers_reject_warm_invalid_and_unavailable_settings() {
    let (dir, app, _ccx) = fixture().await;
    warm_malformed_workspace(dir.path(), &app).await;
    let path = crate::runtime_settings::project_coordination_path(&dir.path().join("project"));
    for (bad_file, error) in [
        (
            &b"python_tool_enabled: [\n"[..],
            "project coordination settings invalid",
        ),
        // Invalid UTF-8 gives a stable read error without racing the metadata checks.
        (&b"\xff"[..], "project coordination settings unavailable"),
    ] {
        std::fs::write(&path, bad_file).unwrap();
        assert_eq!(
            PythonWorkspace::for_chat(&app, "python-test")
                .await
                .unwrap_err(),
            error
        );
        assert_eq!(
            PythonWorkspace::existing_for_chat(&app, "python-test")
                .await
                .unwrap_err(),
            error
        );
        assert_eq!(
            crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                .await
                .unwrap_err(),
            error
        );
    }
    let session = app.chat.sessions.read().await["python-test"].clone();
    assert_eq!(settings_notices(&session).await, 0);
}

#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn r11_python_turn_uses_warm_settings_with_one_notice() {
    let (dir, app, ccx) = fixture().await;
    // Direct tool invocation bypasses Send's committed-mode preflight. Publish the
    // real project's modes as startup does; warming coordination settings is separate.
    crate::http::routers::v1::client_state::refresh::publish_startup_modes(&app.gcx).await;
    warm_malformed_workspace(dir.path(), &app).await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    // A nested engine read resolves settings again (including the workspace view).
    let message = run(
        ccx,
        "s = await engine('session.status')\nassert s['data']['status'] == 'running'",
        false,
    )
    .await;
    assert_eq!(message.tool_failed, Some(false), "{message:?}");
    assert_eq!(settings_notices(&session).await, 1);
}

#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn r11_python_without_a_notice_owner_rejects_warm_malformed_settings() {
    let (dir, app, ccx) = fixture().await;
    warm_malformed_workspace(dir.path(), &app).await;
    app.chat.sessions.write().await.remove("python-test");
    ccx.lock().await.subchat_scope = Some(crate::yaml_configs::mode_scope::ModeScope::Project(
        dunce::canonicalize(dir.path().join("project")).unwrap(),
    ));
    let result = ToolPython::default()
        .tool_execute(
            ccx,
            &"without-owner".to_owned(),
            &HashMap::from([("code".into(), json!("1 + 2"))]),
        )
        .await;
    assert_eq!(
        result.err().as_deref(),
        Some("project coordination settings invalid")
    );
}

/// A run that opened the old settings must not bind a helper disabled by the replacement.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial(runtime_settings)]
async fn a_python_run_that_read_replaced_settings_cannot_use_the_disabled_llm_helper() {
    use crate::runtime_settings::{
        project_coordination_path, python_coordination_for_project, COORDINATION_OPENED_GATE,
    };
    let (dir, _app, ccx) = fixture().await;
    let root = dir.path().join("project");
    let path = project_coordination_path(&root);
    std::fs::write(&path, "python_max_llm_calls: 10\n").unwrap();
    let staged = path.with_extension("yaml.staged");
    std::fs::write(&staged, "python_max_llm_calls: 0\n").unwrap();
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let run = tokio::spawn(COORDINATION_OPENED_GATE.scope(
        (entered.clone(), release.clone()),
        async move {
            ToolPython::default()
                .tool_execute(
                    ccx,
                    &"replaced".into(),
                    &HashMap::from([("code".into(), json!("llm"))]),
                )
                .await
        },
    ));
    // The run holds the allow open; the deny replaces it and another reader observes it.
    entered.notified().await;
    std::fs::rename(&staged, &path).unwrap();
    assert_eq!(
        python_coordination_for_project(&root)
            .await
            .unwrap()
            .0
            .python_max_llm_calls,
        0
    );
    // This read, and every later one of the run's own, goes on.
    let releaser = tokio::spawn(async move {
        loop {
            release.notify_one();
            entered.notified().await;
        }
    });
    let outcome = run.await.unwrap();
    releaser.abort();
    let (_, messages) = outcome.unwrap();
    assert!(matches!(messages.as_slice(), [ContextEnum::ChatMessage(m)]
        if m.tool_failed == Some(true) && m.extra["python"]["error"]["type"] == "NameError"));
}

async fn settings_notices_saying(
    session: &AMutex<crate::chat::types::ChatSession>,
    text: &str,
) -> usize {
    let live = session.lock().await;
    live.messages
        .iter()
        .filter(|message| {
            crate::chat::recovery::is_settings_notice(message)
                && message.content.content_text_only() == text
        })
        .count()
}

#[tokio::test]
async fn a_durable_settings_notice_never_holds_the_chat_during_the_authority_check() {
    use crate::chat::goal_execution::GoalExecution;
    use crate::chat::recovery::{notify_settings_fallback, SettingsNoticeOwner};
    use crate::coordination::reconcile::GOAL_AUTHORITY_CHECK_GATE;
    use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
    use refact_work_core::store::{CoordinationStore, records::now_ms};
    use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};

    let (_dir, app, _ccx) = fixture().await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    let settings = CoordinationSettings::default();
    let store = Arc::new(CoordinationStore::open_in_memory(&settings).await.unwrap());
    let access = store.authorize(ProjectKey::new("durable-notice"));
    let key = WorkKey::goal("durable-notice");
    let goal = store
        .import_goal_work(&access, &key, "python-test", json!({"status":"active"}))
        .await
        .unwrap();
    let leases = Arc::new(
        LeaseManager::new(store.clone(), access.clone(), "python-engine", &settings).unwrap(),
    );
    let (mut intent, authority) =
        LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, "python-test")
            .await
            .unwrap();
    intent.dispatched(now_ms()).await.unwrap();
    intent.acknowledged(now_ms()).await.unwrap();
    let attempt = {
        let live = session.lock().await;
        Arc::new(GoalExecution::capture(authority, &session, &live).unwrap())
    };
    let owner = SettingsNoticeOwner::capture(&*session.lock().await).in_attempt(Some(attempt));

    // The durable store is asked while the chat stays free for its other commands.
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let landing = tokio::spawn({
        let (app, owner) = (app.clone(), owner.clone());
        GOAL_AUTHORITY_CHECK_GATE.scope((entered.clone(), release.clone()), async move {
            notify_settings_fallback(&app, "python-test", Some(owner), "checked notice".into())
                .await
        })
    });
    entered.notified().await;
    let other = tokio::time::timeout(Duration::from_secs(2), session.lock())
        .await
        .expect("another command waited for the durable store");
    drop(other);
    release.notify_one();
    landing.await.unwrap();
    assert_eq!(settings_notices_saying(&session, "checked notice").await, 1);
    store
        .stop_goal_work_guarded(
            &access,
            &key,
            goal.revision,
            "python-test",
            json!({"status":"stopped"}),
            (),
        )
        .await
        .unwrap();
    // A nested engine-policy or retry fallback holds the same captured owner, but only the
    // store has revoked the attempt. An ordinary turn-owner check would still admit it.
    notify_settings_fallback(&app, "python-test", Some(owner), "nested after stop".into()).await;
    assert_eq!(
        settings_notices_saying(&session, "nested after stop").await,
        0
    );
    intent.terminal(now_ms()).await.unwrap();
}

#[tokio::test]
async fn a_cancelled_attempts_queued_settings_notice_is_dropped_at_settlement() {
    use crate::chat::goal_execution::GoalExecution;
    use crate::chat::recovery::{notify_settings_fallback_in, SettingsNoticeOwner};
    use crate::coordination::{launch_intents::LaunchIntent, leases::LeaseManager};
    use refact_work_core::store::{CoordinationStore, records::now_ms};
    use refact_work_core::{CoordinationSettings, ProjectKey, WorkKey};

    let (_dir, app, _ccx) = fixture().await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    let settings = CoordinationSettings::default();
    let store = Arc::new(CoordinationStore::open_in_memory(&settings).await.unwrap());
    let access = store.authorize(ProjectKey::new("cancelled-notice"));
    let key = WorkKey::goal("cancelled-notice");
    let goal = store
        .import_goal_work(&access, &key, "python-test", json!({"status":"active"}))
        .await
        .unwrap();
    let leases = Arc::new(
        LeaseManager::new(store.clone(), access.clone(), "python-engine", &settings).unwrap(),
    );
    let (mut intent, authority) =
        LaunchIntent::claim_for_goal(leases, key.run(1), goal.revision, "python-test")
            .await
            .unwrap();
    intent.dispatched(now_ms()).await.unwrap();
    intent.acknowledged(now_ms()).await.unwrap();
    let attempt = {
        let live = session.lock().await;
        Arc::new(GoalExecution::capture(authority, &session, &live).unwrap())
    };
    let owner = SettingsNoticeOwner::capture(&*session.lock().await);
    // In a running turn the notice waits for its boundary; once the attempt's execution is
    // cancelled in this chat, the drain drops it.
    for cancelled in [false, true] {
        let text = format!("queued notice, cancelled: {cancelled}");
        {
            let mut live = session.lock().await;
            live.turn_depth = 1;
            live.project_goal_execution = Some(attempt.clone());
        }
        notify_settings_fallback_in(&app, &attempt, Some(owner.clone()), text.clone()).await;
        {
            let mut live = session.lock().await;
            assert_eq!(
                live.post_tool_side_effects.len(),
                1,
                "cancelled: {cancelled}"
            );
            if cancelled {
                live.cancel_execution();
            }
            live.drain_post_tool_side_effects();
            live.turn_depth = 0;
            live.project_goal_execution = None;
        }
        assert_eq!(
            settings_notices_saying(&session, &text).await,
            usize::from(!cancelled),
            "cancelled: {cancelled}"
        );
    }
    store
        .stop_goal_work_guarded(
            &access,
            &key,
            goal.revision,
            "python-test",
            json!({"status":"stopped"}),
            (),
        )
        .await
        .unwrap();
    intent.terminal(now_ms()).await.unwrap();
}

#[test]
fn rendered_error_stdout_and_result_are_complete() {
    let extra = json!({"error":{"type":"Error","message":"x".repeat(5000),"traceback":"trace"},"state":{"persisted":true}});
    let result = "é".repeat(10000);
    let stdout = "out".repeat(10000);
    assert_eq!(
        crate::python_tool::render::render(&result, &stdout, &extra, "", ""),
        format!(
            "Error: Error: {}\n\nResult:\n{result}\n\nPrinted output:\n{stdout}\n\ntrace",
            "x".repeat(5000)
        )
    );
}

async fn writable_fixture() -> (tempfile::TempDir, AppState, Arc<AMutex<AtCommandsContext>>) {
    let fixture = fixture().await;
    let session = fixture.1.chat.sessions.read().await["python-test"].clone();
    session.lock().await.thread.auto_approve_editing_tools = true;
    fixture
}

async fn run(ccx: Arc<AMutex<AtCommandsContext>>, code: &str, restart: bool) -> ChatMessage {
    let (app, chat) = {
        let ctx = ccx.lock().await;
        (ctx.app.clone(), ctx.chat_id.clone())
    };
    let message = run_live(ccx, code, restart).await;
    if message.extra["python"]["state"]["pending"] == true {
        assert_eq!(
            app.python_tool
                .registry
                .wait_for_state_publication(&chat)
                .await,
            "saved"
        );
    }
    if let Some(dir) = message.extra["python"]["run_dir"].as_str() {
        // Foreground output publication is awaited before run_live returns. Later workspace
        // notifications cannot make a failed write succeed; show which files made it to disk.
        let dir = std::path::Path::new(dir);
        let summary = crate::python_tool::workspace::RUN_SUMMARY_FILE;
        if let Err(error) = std::fs::read(dir.join(summary)) {
            let sidecars = ["stdout.txt", "result.json", "run.json"].map(|name| {
                let metadata = std::fs::metadata(dir.join(name))
                    .map(|metadata| metadata.is_file())
                    .map_err(|error| (error.kind(), error.raw_os_error()));
                (name, metadata)
            });
            let run_metadata = std::fs::read(dir.join("run.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .map(|metadata| {
                    (
                        metadata["status"].clone(),
                        metadata["error"]["type"] == "RunAbandoned",
                    )
                });
            let publish_error = &message.extra["sidecar_publication_error"];
            panic!(
                "run sidecars were not published: {summary}: {error:?}; \
                 files: {sidecars:?}; run.json (status, abandoned): {run_metadata:?}; \
                 publication error: {publish_error}"
            );
        }
    }
    message
}

async fn run_live(ccx: Arc<AMutex<AtCommandsContext>>, code: &str, restart: bool) -> ChatMessage {
    let (_, messages) = ToolPython::default()
        .tool_execute(
            ccx,
            &uuid::Uuid::new_v4().to_string(),
            &HashMap::from([
                ("code".into(), json!(code)),
                ("restart".into(), json!(restart)),
            ]),
        )
        .await
        .unwrap();
    match messages.into_iter().next().unwrap() {
        ContextEnum::ChatMessage(m) => m,
        _ => panic!("expected message"),
    }
}
#[tokio::test]
async fn runs_code_and_returns_result_text_and_extra() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(ccx, "print('hello')\n1 + 2", false).await;
    assert_eq!(m.tool_failed, Some(false));
    assert!(m.content.content_text_only().contains("Result:\n3"));
    assert!(m.content.content_text_only().contains("hello"));
    assert_eq!(m.extra["python"]["status"], "completed");
}
#[tokio::test]
async fn committed_privacy_python_run_does_not_wait_for_policy_io() {
    let (_dir, app, ccx) = fixture().await;
    *app.gcx.privacy_settings.write().unwrap() =
        Arc::new(crate::privacy::PrivacySettings::default());
    let root = crate::files_correction::get_active_project_path(app.gcx.clone())
        .await
        .unwrap();
    let before = crate::python_tool::workspace::arm_pause(&root, "before_run_privacy");
    let after = crate::python_tool::workspace::arm_pause(&root, "after_run_privacy");
    let held = app.gcx.privacy_policy_io.lock().await;
    let run = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(run(ccx, "1 + 2", false)));
    before.reached().await;
    before.release();
    tokio::time::timeout(std::time::Duration::from_millis(100), after.reached())
        .await
        .expect("Python run privacy setup must not wait for privacy policy I/O");
    after.release();
    drop(held);
    let message = run.await.unwrap();
    assert_eq!(message.tool_failed, Some(false));
    assert!(message.content.content_text_only().contains("Result:\n3"));
}

#[tokio::test]
async fn python_filename_rules_use_the_published_workspace_roots() {
    let (_dir, app, _) = fixture().await;
    let root = app.gcx.documents_state.workspace_folders.lock().unwrap()[0].clone();
    let policy = refact_privacy::parse_policy_yaml("blocked: [config/secret.txt]\n").unwrap();
    crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
        .await
        .unwrap();
    app.gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clear();
    let privacy = crate::privacy::filename_filter::committed(&app.gcx).unwrap();
    let snapshot = python_filename_filter(&privacy, "test/model", None, None).unwrap();
    let filter = refact_python_kernel::hostfs::FilenameFilter::new(&snapshot).unwrap();
    assert!(!filter.allows(&root.join("config/secret.txt")));
    assert!(filter.allows(&root.join("config/ordinary.txt")));
}

#[tokio::test]
async fn exception_marks_tool_failed_with_traceback() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(ccx, "1 / 0", false).await;
    assert_eq!(m.tool_failed, Some(true));
    assert_eq!(m.extra["python"]["error"]["type"], "ZeroDivisionError");
    assert!(!m.extra["python"]["error"]["traceback"]
        .as_str()
        .unwrap()
        .is_empty());
}
#[tokio::test]
async fn combined_python_output_is_saved_once_per_call_after_rendering() {
    let (_dir, app, ccx) = fixture().await;
    let calls = [
        call("large", "print('a' * 33000)\n'b' * 33000", false),
        call("small", "42", false),
    ];
    let messages = execute(app, &calls).await;
    let [large, small] = messages.as_slice() else {
        panic!("expected one result per call")
    };
    assert_eq!(large.tool_call_id, "large");
    assert_eq!(large.tool_failed, Some(false));
    assert_eq!(small.tool_call_id, "small");
    assert!(small.content.content_text_only().ends_with("Result:\n42"));
    assert!(!small.extra.contains_key("result_artifact"));
    let text = large.content.content_text_only();
    assert!(text.chars().count() < 64_000);
    let manifest = &large.extra["result_artifact"];
    let name = manifest["path"].as_str().unwrap();
    assert!(text.contains(name));
    assert!(text.contains("ARTIFACTS_DIR"));
    let next = run(
        ccx,
        &format!("read(ARTIFACTS_DIR + '/{name}', numbered=False)"),
        false,
    )
    .await;
    let contents = saved_result(&next.extra["python"]);
    assert_eq!(
        contents,
        format!(
            "State: save pending\n\nResult:\n\"{}\"\n\nPrinted output:\n{}\n",
            "b".repeat(33_000),
            "a".repeat(33_000)
        )
    );
}

#[tokio::test]
async fn background_python_error_spills_after_the_configured_limit() {
    let (dir, app, _) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_result_chars: 1000\n",
    )
    .unwrap();
    let calls = [call(
        "background",
        "print('x' * 1200)\nraise ValueError('oops')",
        true,
    )];
    let receipt = execute(app.clone(), &calls).await;
    let id = receipt[0].extra["tool_job"]["job_id"].as_str().unwrap();
    let terminal = tokio::time::timeout(
        Duration::from_secs(20),
        app.runtime.tool_jobs.wait_terminal("python-test", id),
    )
    .await
    .unwrap()
    .unwrap();
    let result = terminal.result.unwrap();
    let message = &result.messages[0];
    let text = message.content.content_text_only();
    assert_eq!(message.tool_failed, Some(true));
    assert!(text.starts_with("Error: ValueError: oops"));
    assert!(text.chars().count() <= 1000);
    let name = message.extra["result_artifact"]["path"].as_str().unwrap();
    assert!(text.contains(name));
    let workspace =
        std::path::Path::new(message.extra["python"]["workspace_dir"].as_str().unwrap());
    let full = std::fs::read_to_string(workspace.join("artifacts").join(name)).unwrap();
    assert!(full.starts_with("Error: ValueError: oops"));
    assert!(full.contains(&"x".repeat(1200)));
}

#[tokio::test]
async fn large_print_only_run_keeps_stdout_in_model_text_and_run_log() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(ccx.clone(), "print('😀a' * 250000 + 'END')", false).await;
    let stdout = format!("{}END\n", "😀a".repeat(250000));
    assert!(m.content.content_text_only().contains(&stdout));
    let python = &m.extra["python"];
    assert_eq!(python["stdout_bytes"], stdout.len());
    let run_dir = std::path::Path::new(python["run_dir"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(run_dir.join("stdout.txt")).unwrap(),
        stdout
    );
    let id = python["run_id"].as_str().unwrap();
    let next = run(
        ccx,
        &format!("open(RUNS_DIR+'/{id}/stdout.txt').read()[-4:]"),
        false,
    )
    .await;
    assert_eq!(saved_result(&next.extra["python"]), json!("END\n"));
}
#[tokio::test]
async fn routine_read_keeps_model_text_and_saved_outputs() {
    let (dir, _app, ccx) = fixture().await;
    let line = format!("{}\n", "é".repeat(80));
    let body = format!("{}tail marker\n", line.repeat(160));
    std::fs::write(dir.path().join("project/notes.txt"), &body).unwrap();
    let m = run(
        ccx,
        "t = read('notes.txt', numbered=False)\nprint(t, end='')\nt",
        false,
    )
    .await;
    let python = &m.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let text = m.content.content_text_only();
    assert!(text.contains(&format!("Result:\n{}", json!(body))));
    assert!(text.contains(&format!("Printed output:\n{body}")));
    assert!(!text.contains(python["run_dir"].as_str().unwrap()));
    assert_eq!(python["stdout_bytes"], body.len());
    let run_dir = std::path::Path::new(python["run_dir"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(run_dir.join("stdout.txt")).unwrap(),
        body
    );
    assert_eq!(saved_result(python), json!(body));
}

#[tokio::test]
async fn long_output_never_pushes_out_error_and_state_lines() {
    let (dir, _app, ccx) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_result_chars: 1000\npython_max_state_bytes: 1048576\n",
    )
    .unwrap();
    let message = format!("boom {}", "z".repeat(400));
    let m = run(
        ccx,
        &format!("big = 'b' * 2000000\nprint('y' * 50000)\nraise ValueError('{message}')"),
        false,
    )
    .await;
    let text = m.content.content_text_only();
    assert_eq!(m.tool_failed, Some(true));
    assert!(text.contains(&"y".repeat(50000)));
    assert!(
        text.starts_with(&format!(
            "Error: ValueError: {message}\nState: not saved (state is 2.0 MB, over the limit 1.0 MB); variables stay in memory\n\nPrinted output:\nyyy"
        )),
        "{text}"
    );
}
#[tokio::test]
async fn display_notes_do_not_displace_script_output() {
    let (dir, _app, ccx) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_result_chars: 1000\n",
    )
    .unwrap();
    let m = run(
        ccx,
        "for i in range(14):\n    show([{'a': i}], title=f'table {i}')\nprint('y' * 50000)\n'r' * 50000",
        false,
    )
    .await;
    let text = m.content.content_text_only();
    assert!(text.contains(&"r".repeat(50000)));
    assert!(text.contains(&"y".repeat(50000)));
    assert!(text.contains("shown to the user: table"), "{text}");
    assert!(text.contains("Printed output:\nyyy"), "{text}");
}
#[tokio::test]
async fn a_literal_repr_key_does_not_replace_the_returned_dictionary() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(ccx, "{'__repr__': 'label', 'other': 'x' * 5000}", false).await;
    let result = saved_result(&m.extra["python"]);
    assert_eq!(result["other"], "x".repeat(5000));
    let text = serde_json::to_string_pretty(&result).unwrap();
    assert!(m.content.content_text_only().contains(&text));
}
#[tokio::test]
async fn results_show_non_json_values_readably_without_a_limit_note() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(
        ccx,
        "from pathlib import Path\nimport datetime\n[Path('a/b'), {1, 2}, b'abc', {1: 'a'}, datetime.date(2024, 1, 2)]",
        false,
    )
    .await;
    let text = m.content.content_text_only();
    for part in [
        "PosixPath('a/b')",
        "[\n    1,\n    2\n  ]",
        "b'abc'",
        "{1: 'a'}",
        "datetime.date(2024, 1, 2)",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("over the result limit"), "{text}");
}
#[tokio::test]
async fn oversized_helper_arguments_report_the_measured_size() {
    let (dir, _app, ccx) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_nested_result_bytes: 65536\n",
    )
    .unwrap();
    let m = run(ccx, "help('x' * 100000)", false).await;
    let message = m.extra["python"]["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("help() arguments are too large to send: at least "),
        "{message}"
    );
    assert!(
        message.ends_with(" bytes, over the 65536-byte limit; pass a file path or a smaller value"),
        "{message}"
    );
}
#[tokio::test]
async fn a_refused_binding_fails_the_run_and_keeps_the_session() {
    let (_dir, _app, ccx) = fixture().await;
    run(ccx.clone(), "x = 41", false).await;
    let m = run(ccx.clone(), "print('ran')\nPROJECT_ROOT = 'x'", false).await;
    assert_eq!(m.extra["python"]["status"], "failed");
    assert_eq!(m.extra["python"]["error"]["type"], "SyntaxError");
    assert_eq!(m.extra["python"]["error"]["line"], 2);
    assert!(m.extra["python"]["error"]["message"]
        .as_str()
        .unwrap()
        .starts_with("line 2 binds 'PROJECT_ROOT', a constant set before every run."));
    assert_eq!(m.extra["python"]["stdout_preview"], "");
    let m = run(ccx, "x + 1", false).await;
    assert!(m.content.content_text_only().contains("Result:\n42"));
}
#[tokio::test]
async fn known_interpreter_gaps_get_a_hint_under_the_error() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(ccx.clone(), "x = 1\ndel x", false).await;
    let hint = m.extra["python"]["error"]["hint"].as_str().unwrap();
    assert!(hint.starts_with("del is not supported"), "{hint}");
    let text = m.content.content_text_only();
    assert!(
        text.starts_with("Error: NotImplementedError: ")
            && text.contains(&format!("'del' statement\nHint: {hint}")),
        "{text}"
    );
    let m = run(ccx, "1 / 0", false).await;
    assert!(m.extra["python"]["error"].get("hint").is_none());
    assert!(!m.content.content_text_only().contains("Hint:"));
}
#[tokio::test]
async fn inline_python_delivers_its_held_incident_as_context_not_a_second_turn() {
    use refact_lsp::feeds::delivery::{is_feed_context, runner_context};
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    app.runtime
        .tool_jobs
        .set_test_inline_budget(Some(Duration::from_secs(15)));
    let chat = "python-test";
    let script = r#"
channel = await feeds.channel("job")
sub = await feeds.subscribe(channel, model="wake", max_events=1)
await channel.emit(42, summary="incident while attached")
assert (await sub.next(timeout=1)).seq == 1
assert (await sub.status()).wake_held == 1
"#;
    let out = execute(app.clone(), &[call("inline-feed", script, false)]).await;
    assert_eq!(out[0].extra["python"]["status"], "completed", "{out:?}");
    let context = runner_context(&app, chat);
    assert_eq!(context.len(), 1, "{context:?}");
    assert!(is_feed_context(&context[0]));
    assert!(context[0]
        .content
        .content_text_only()
        .contains("incident while attached"));
    assert!(runner_context(&app, chat).is_empty());
    let session = app.chat.sessions.committed_session(chat).unwrap();
    let state = session.lock().await;
    assert!(state.pending_deliveries.is_empty());
    assert!(state.delivery_wake_sources.is_empty());
    assert!(!state
        .messages
        .iter()
        .any(refact_lsp::feeds::delivery::is_feed_message));
    drop(state);
    app.runtime.feeds.end_chat(chat);
}

#[tokio::test]
async fn automation_handles_have_independent_cursors_and_outlive_the_python_program() {
    let (_dir, app, ccx) = fixture().await;
    let first = run(
        ccx.clone(),
        r#"
assert "feeds" in tools() and "desktop" in tools()
assert "_refact_feeds" not in tools() and "_refact_desktop" not in tools()
assert "feeds.subscribe" in help("feeds.subscribe?")
assert "desktop.window" in help("desktop.window?")
assert "desktop" not in available_tools()["native"]
assert not (await desktop.status()).enabled
q = desktop.window("Build Monitor").table("Runs").row(ID="42").cell("State")
assert q.equals("Failed")["domain"] == "desktop"
source = await feeds.channel("triage")
sub = await feeds.subscribe(source, name="retry", chat="off", model="off")
local = await feeds.subscribe(source, name="local", scope="run", chat="off", model="off")
await source.emit({"n": 0})
assert (await sub.next(timeout=2)).seq == 1
assert (await local.next(timeout=2)).seq == 1
assert (await desktop.progress("Triage", controls={"branch":"all"}))["branch"] == "all"
assert await desktop.checkpoint("next", {"seq":1, "id": sub.id}) is None
"#,
        false,
    )
    .await;
    assert_eq!(
        first.tool_failed,
        Some(false),
        "{}",
        first.content.content_text_only()
    );
    assert!(app.runtime.automation.snapshot("python-test").is_none());
    let second = run(
        ccx.clone(),
        r#"
assert q.equals("Passed")["kind"] == "equals"
assert await local.next(timeout=2) is None
again = await feeds.get("retry")
assert again.id == sub.id
assert (await again.next(timeout=2)).seq == 1
try:
    await sub.next(timeout=0)
    assert False, "empty live feed did not time out"
except TimeoutError:
    pass
await source.emit({"n": 2})
assert (await sub.next(timeout=2)).seq == 2
assert (await again.next(timeout=2)).seq == 2
"#,
        false,
    )
    .await;
    assert_eq!(
        second.tool_failed,
        Some(false),
        "{}",
        second.content.content_text_only()
    );
    let last = run(
        ccx,
        r#"
mark = await desktop.resume("next")
remaining = await feeds.get("retry")
assert mark["id"] == remaining.id
page = await remaining.read(after=mark["seq"])
assert [item.seq for item in page.items] == [2]
await remaining.stop()
assert await remaining.next(timeout=1) is not None
assert await remaining.next(timeout=1) is not None
assert await remaining.next(timeout=1) is None
"#,
        true,
    )
    .await;
    assert_eq!(
        last.tool_failed,
        Some(false),
        "{}",
        last.content.content_text_only()
    );
    app.runtime.feeds.end_chat("python-test");
    assert!(!app.runtime.feeds.has_live("python-test"));
}

#[tokio::test]
async fn automation_show_delivers_the_selected_frame_as_a_real_image_part() {
    let (_dir, _app, ccx) = fixture().await;
    let message=run(ccx,r#"
await _rf_show("image/png", "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
print("selected")
"#,false).await;
    assert_eq!(
        message.tool_failed,
        Some(false),
        "{}",
        message.content.content_text_only()
    );
    assert!(!message.content.content_text_only().contains("iVBOR"));
    let ChatContent::Multimodal(parts) = message.content else {
        panic!("missing selected image")
    };
    let images: Vec<_> = parts.iter().filter(|part| part.is_image()).collect();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].m_type, "image/png");
    assert!(images[0].m_content.starts_with("iVBOR"));
}

#[tokio::test]
async fn variables_persist_between_runs() {
    let (_dir, _app, ccx) = fixture().await;
    run(ccx.clone(), "x = 41", false).await;
    let m = run(ccx, "x + 1", false).await;
    assert!(m.content.content_text_only().contains("Result:\n42"));
}
#[tokio::test]
async fn restart_clears_variables_but_keeps_artifacts() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(
        ccx.clone(),
        "x = 41\nfrom pathlib import Path\nPath(ARTIFACTS_DIR + '/keep.txt').write_text('kept')",
        false,
    )
    .await;
    assert_eq!(m.tool_failed, Some(false));
    let m = run(ccx.clone(), "x", true).await;
    assert_eq!(m.extra["python"]["error"]["type"], "NameError");
    let m = run(
        ccx,
        "from pathlib import Path\nPath(ARTIFACTS_DIR + '/keep.txt').read_text()",
        false,
    )
    .await;
    assert!(m.content.content_text_only().contains("kept"));
}
#[tokio::test]
async fn python_execution_uses_its_bound_project_not_the_first_open_folder() {
    let (dir, app, ccx) = fixture().await;
    let bound = dir.path().join("project");
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    for (root, value) in [(&bound, "bound"), (&other, "other")] {
        std::fs::write(root.join("which.txt"), value).unwrap();
    }
    *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![other, bound];
    let reply = run(
        ccx,
        "from pathlib import Path\nPath('which.txt').read_text()",
        false,
    )
    .await;
    assert_eq!(reply.tool_failed, Some(false));
    assert!(
        reply.content.content_text_only().contains("bound"),
        "{reply:?}"
    );
}

#[tokio::test]
async fn legacy_project_opt_out_cannot_disable_python() {
    let (dir, _app, ccx) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_tool_enabled: false\n",
    )
    .unwrap();
    let reply = run(ccx, "6 * 7", false).await;
    assert_eq!(reply.tool_failed, Some(false));
    assert!(reply.content.content_text_only().contains("Result:\n42"));
}

struct FixtureTool {
    serial: bool,
}
#[async_trait]
impl Tool for FixtureTool {
    async fn tool_execute(
        &mut self,
        _: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        if let Some(path) = args.get("started").and_then(Value::as_str) {
            tokio::fs::write(path, "started").await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(
            args.get("ms").and_then(Value::as_u64).unwrap_or(30),
        ))
        .await;
        if let Some(path) = args.get("finished").and_then(Value::as_str) {
            tokio::fs::write(path, "finished").await.unwrap();
        }
        let mut m = ChatMessage {
            role: "tool".into(),
            tool_call_id: id.clone(),
            content: ChatContent::SimpleText("fixture output".into()),
            ..Default::default()
        };
        if args.get("fail") == Some(&Value::Bool(true)) {
            m.tool_failed = Some(true);
            m.content = ChatContent::SimpleText(
                "⚠️ Worktree scope: shell cwd/workdir is enforced as 'test'\nSTDOUT\n```\nhello\n```\nSTDERR\n```\nmissing file\n```".into(),
            );
        }
        m.extra.insert("tool_output".into(), json!({"answer":42}));
        if args.get("images") == Some(&Value::Bool(true)) {
            m.content = ChatContent::Multimodal(vec![crate::call_validation::MultimodalElement {
                m_type: "image/png".into(),
                m_content: args.get("ms").map(Value::to_string).unwrap_or_default(),
            }]);
        }
        if let Some(privacy) = args.get("privacy") {
            m.extra.insert("privacy".into(), privacy.clone());
        }
        if let Some(observation) = args.get("observation") {
            m.extra
                .insert("privacy_observation".into(), observation.clone());
        }
        Ok((false, vec![ContextEnum::ChatMessage(m)]))
    }
    fn tool_description(&self) -> ToolDesc {
        let mut d = ToolPython::default().tool_description();
        d.name = if self.serial {
            "serial_fixture"
        } else {
            "fixture"
        }
        .into();
        d.allow_parallel = !self.serial;
        d.input_schema = json!({"type":"object","properties":{"ms":{"type":"integer"},"fail":{"type":"boolean"},"images":{"type":"boolean"},"privacy":{"type":"object"},"observation":{"type":"object"},"started":{"type":"string"},"finished":{"type":"string"}}});
        d
    }
}
pub(crate) fn with_tools(mut app: AppState) -> AppState {
    app.tool_registry = Arc::new(
        crate::app_state::AppToolRegistry::with_fixture_tool_factory(
            app.gcx.clone(),
            Arc::new(|| {
                vec![
                    Box::new(ToolPython::default()),
                    Box::new(FixtureTool {
                        serial: false,
                    }),
                    Box::new(FixtureTool {
                        serial: true,
                    }),
                ]
            }),
        ),
    );
    app
}
/// Answers with the mutable vector it was built in and the model its call runs with.
struct TurnPoolProbe {
    vector: usize,
}
#[async_trait]
impl Tool for TurnPoolProbe {
    async fn tool_execute(
        &mut self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        _args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let model = INVOCATION
            .try_with(|invocation| invocation.model.clone())
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut m = ChatMessage::new(
            "tool".into(),
            format!("vector {} model {model}", self.vector),
        );
        m.tool_call_id = id.clone();
        Ok((false, vec![ContextEnum::ChatMessage(m)]))
    }
    fn tool_description(&self) -> ToolDesc {
        let mut d = ToolPython::default().tool_description();
        d.name = "turn_pool_probe".into();
        d.input_schema = json!({"type":"object","properties":{}});
        d
    }
}
struct SnapshotsOn(Option<std::ffi::OsString>);
impl SnapshotsOn {
    fn set() -> Self {
        let previous = std::env::var_os(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV);
        std::env::set_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV, "1");
        Self(previous)
    }
}
impl Drop for SnapshotsOn {
    fn drop(&mut self) {
        match self.0.take() {
            Some(previous) => {
                std::env::set_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV, previous)
            }
            None => std::env::remove_var(crate::app_state::TOOL_CATALOG_SNAPSHOTS_ENV),
        }
    }
}
// The calls a script makes run with the model the turn's catalog and pool were acquired for,
// not the chat's own model, and so from the turn's pool.
#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn nested_calls_run_with_the_turn_model_from_the_turn_pool() {
    let _snapshots = SnapshotsOn::set();
    let (_dir, app, _) = fixture().await;
    let vectors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory_vectors = vectors.clone();
    let app = AppState {
        tool_registry: Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                app.gcx.clone(),
                Arc::new(move || {
                    let vector = factory_vectors.fetch_add(1, Ordering::SeqCst);
                    vec![
                        Box::new(ToolPython::default()) as Box<dyn Tool + Send>,
                        Box::new(TurnPoolProbe {
                            vector,
                        }),
                    ]
                }),
            ),
        ),
        ..app
    };
    let session = app.chat.sessions.read().await["python-test"].clone();
    let thread = {
        let mut session = session.lock().await;
        session.thread.model = "chat-model".into();
        session.thread.clone()
    };
    let messages = crate::chat::tools::execute_tools(
        app.clone(),
        &[call(
            "probe",
            "r = await turn_pool_probe()\nr['text']",
            false,
        )],
        &[],
        &thread,
        "agent",
        Some("turn-model"),
        crate::chat::tools::ExecuteToolsOptions {
            structured_output: true,
            ..Default::default()
        },
    )
    .await
    .0;
    let preview = messages[0].extra["python"]["result_preview"]
        .as_str()
        .unwrap_or_default();
    // Vector 0 is the turn's catalog and vector 1 its pool, which the nested call ran from.
    assert!(
        preview.contains("vector 1 model turn-model"),
        "{:?}",
        messages[0]
    );
    assert_eq!(
        vectors.load(Ordering::SeqCst),
        2,
        "no vector beyond the turn's catalog and pool"
    );
}
/// Asks before every call; counts the calls it ran.
struct AskingProbe {
    runs: Arc<std::sync::atomic::AtomicUsize>,
}
#[async_trait]
impl Tool for AskingProbe {
    async fn tool_execute(
        &mut self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        _args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let mut m = ChatMessage::new("tool".into(), "asked and ran".into());
        m.tool_call_id = id.clone();
        Ok((false, vec![ContextEnum::ChatMessage(m)]))
    }
    fn tool_description(&self) -> ToolDesc {
        let mut d = ToolPython::default().tool_description();
        d.name = "asking_probe".into();
        d.input_schema = json!({"type": "object", "properties": {}});
        d.allow_parallel = false;
        d
    }
    async fn match_against_confirm_deny(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        _args: &HashMap<String, Value>,
    ) -> Result<refact_tool_api::MatchConfirmDeny, String> {
        Ok(refact_tool_api::MatchConfirmDeny {
            result: refact_tool_api::MatchConfirmDenyResult::CONFIRMATION,
            command: "asking_probe".into(),
            rule: "asking probe".into(),
        })
    }
}
/// Holds a run until the test lets it go, after telling the test it got there.
struct GateProbe {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl Tool for GateProbe {
    async fn tool_execute(
        &mut self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        _args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        self.entered.notify_one();
        self.release.notified().await;
        let mut m = ChatMessage::new("tool".into(), "released".into());
        m.tool_call_id = id.clone();
        Ok((false, vec![ContextEnum::ChatMessage(m)]))
    }
    fn tool_description(&self) -> ToolDesc {
        let mut d = ToolPython::default().tool_description();
        d.name = "gate_probe".into();
        d.input_schema = json!({"type": "object", "properties": {}});
        d.allow_parallel = false;
        d
    }
}
// A detached run keeps the execution context it started in. Its chat attaches a worktree while it
// runs, so the run's next call is checked, and asked about, in the worktree; the person approves
// it there. The call would run in the context the run started in, though, not in the worktree the
// approval was given for: the approval is not taken there, and the call does not run.
#[serial_test::serial(runtime_settings)]
#[tokio::test]
async fn an_approval_for_the_chats_new_scope_is_not_taken_in_a_detached_runs_old_context() {
    use refact_chat_api::{ChatCommand, CommandRequest, PythonApprovalDecisionKind};
    let _snapshots = SnapshotsOn::set();
    let (dir, app, _) = fixture().await;
    // A worktree of the chat's project, registered as `worktree_create` registers one.
    let source = dir.path().join("project");
    let service =
        refact_worktrees::service::WorktreeService::new(app.gcx.cache_dir.clone(), source.clone())
            .unwrap();
    let current = service.load_registry().await.unwrap();
    let root = service.worktree_path_for_id("wt-python").unwrap();
    std::fs::create_dir_all(&root).unwrap();
    let worktree = crate::worktrees::types::WorktreeMeta {
        id: "wt-python".into(),
        kind: "chat".into(),
        root: dunce::canonicalize(&root).unwrap(),
        source_workspace_root: source.clone(),
        repo_root: source.clone(),
        branch: Some("refact/chat/wt-python".into()),
        base_branch: Some("main".into()),
        base_commit: None,
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    let mut next = current.clone();
    next.records
        .push(refact_worktrees::types::WorktreeRegistryRecord {
            creator_chat_id: None,
            meta: worktree.clone(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            last_seen_at: None,
            references: Vec::new(),
            last_known_status: None,
        });
    service
        .compare_and_save_registry(&current, &next)
        .await
        .unwrap();
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (factory_runs, factory_entered, factory_release) =
        (runs.clone(), entered.clone(), release.clone());
    let app = AppState {
        tool_registry: Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                app.gcx.clone(),
                Arc::new(move || {
                    vec![
                        Box::new(ToolPython::default()) as Box<dyn Tool + Send>,
                        Box::new(GateProbe {
                            entered: factory_entered.clone(),
                            release: factory_release.clone(),
                        }),
                        Box::new(AskingProbe {
                            runs: factory_runs.clone(),
                        }),
                    ]
                }),
            ),
        ),
        ..app
    };
    let session = app.chat.sessions.read().await["python-test"].clone();
    let receipt = execute(
        app.clone(),
        &[call(
            "detached-ask",
            "await gate_probe()\nr = await asking_probe()\nr['text']",
            true,
        )],
    )
    .await;
    let job = receipt[0].extra["tool_job"]["job_id"]
        .as_str()
        .expect("a detached run answers with its job")
        .to_owned();
    tokio::time::timeout(Duration::from_secs(20), entered.notified())
        .await
        .expect("the run reached its gate");
    // A later turn attaches a worktree to the chat while the run goes on.
    session.lock().await.thread.worktree = Some(worktree);
    release.notify_one();
    let finished = {
        let app = app.clone();
        let job = job.clone();
        tokio::spawn(async move {
            app.runtime
                .tool_jobs
                .wait_terminal("python-test", &job)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        while !finished.is_finished() {
            let requests = session.lock().await.runtime.python_approvals.clone();
            for request in requests {
                let command = CommandRequest {
                    author: None,
                    native_approval_guard: None,
                    supervision_guard: None,
                    client_request_id: uuid::Uuid::new_v4().to_string(),
                    priority: false,
                    command: ChatCommand::PythonApprovalDecision {
                        request_id: request.request_id,
                        decision: PythonApprovalDecisionKind::AllowOnce,
                    },
                };
                crate::chat::handle_v1_chat_command(
                    axum::extract::State(app.clone()),
                    axum::extract::Path("python-test".into()),
                    serde_json::to_vec(&command).unwrap().into(),
                )
                .await
                .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the run finished");
    let outcome = finished.await.unwrap().unwrap();
    assert_eq!(
        runs.load(Ordering::SeqCst),
        0,
        "the approval was taken in the old context"
    );
    let text = format!("{:?}", outcome.result.unwrap().messages);
    assert!(text.contains("changed or could not be verified"), "{text}");
}
#[tokio::test]
async fn nested_call_result_is_usable_in_script() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let m = execute(
        app,
        &[call(
            "nested",
            "r = await fixture()\nr['data']['answer'] + 1",
            false,
        )],
    )
    .await;
    assert!(
        m[0].content.content_text_only().contains("43"),
        "{:?}",
        m[0].content
    );
    assert_eq!(m[0].extra["python"]["calls_total"], 1);
}

#[test]
fn failed_shared_frame_delivery_suppresses_the_selected_chrome_hint() {
    let hint = Some(json!({"open_browser_tab":true,"runtime_id":"rt","tab_id":"selected"}));
    let spilled = HostResult::Ok(json!({"ok":true,"artifact":{"path":"result.json"}}));
    assert_eq!(delivered_chrome_hint(&spilled, hint.clone()), hint);
    let failed = HostResult::Err {
        exc_type: "RuntimeError".into(),
        message: "Cannot store complete nested result".into(),
    };
    assert_eq!(delivered_chrome_hint(&failed, hint), None);
}

#[tokio::test]
async fn only_a_completed_builtin_chrome_call_can_open_a_project_tab_from_python() {
    struct BrowserProbe(&'static str, Arc<AtomicBool>);

    #[async_trait]
    impl Tool for BrowserProbe {
        async fn tool_execute(
            &mut self,
            _: Arc<AMutex<AtCommandsContext>>,
            id: &String,
            args: &HashMap<String, Value>,
        ) -> Result<(bool, Vec<ContextEnum>), String> {
            let mut result = ChatMessage::new("tool".into(), "browser output".into());
            result.tool_call_id = id.clone();
            let tab = args["tab"].as_str().unwrap();
            if self.0 == "not_chrome" && tab == "close" {
                self.1.store(false, Ordering::Release);
            }
            result.tool_failed = Some(tab == "failed");
            if tab != "closed" {
                result.extra.insert(
                    "browser_project".into(),
                    json!({"open_browser_tab":true, "runtime_id":"runtime", "tab_id":tab, "tab_name":"Docs"}),
                );
            }
            Ok((false, vec![ContextEnum::ChatMessage(result)]))
        }

        fn tool_description(&self) -> ToolDesc {
            let mut desc = ToolPython::default().tool_description();
            desc.name = self.0.into();
            desc.input_schema =
                json!({"type":"object","properties":{"tab":{"type":"string"}},"required":["tab"]});
            desc
        }
    }

    let (_dir, mut app, ccx) = fixture().await;
    let live = Arc::new(AtomicBool::new(true));
    let observed = live.clone();
    app.tool_registry = Arc::new(
        crate::app_state::AppToolRegistry::with_fixture_tool_factory(
            app.gcx.clone(),
            Arc::new(move || {
                vec![
                    Box::new(ToolPython::default()),
                    Box::new(BrowserProbe("chrome", observed.clone())),
                    Box::new(BrowserProbe("not_chrome", observed.clone())),
                ]
            }),
        ),
    );
    let code = "await chrome(tab='first')\nr = await chrome(tab='second')\nr";
    ccx.lock().await.app = app.clone();
    let outer = |id: &str, code: &str| {
        let args = HashMap::from([("code".to_owned(), json!(code))]);
        let ccx = ccx.clone();
        let id = id.to_string();
        let live = live.clone();
        async move {
            let (_, messages) = LIVE_BROWSER_TAB
                .scope(live, ToolPython::default().tool_execute(ccx, &id, &args))
                .await
                .unwrap();
            let ContextEnum::ChatMessage(reply) = messages.into_iter().next().unwrap() else {
                panic!("expected Python reply");
            };
            reply
        }
    };
    let reply = outer("outer", code).await;
    assert_eq!(reply.tool_call_id, "outer");
    assert_eq!(reply.tool_failed, Some(false), "{reply:?}");
    assert_eq!(reply.extra["python"]["calls"][1]["status"], "ok");
    assert_eq!(
        reply.extra.get("browser_project"),
        Some(
            &json!({"open_browser_tab":true,"runtime_id":"runtime","tab_id":"second","tab_name":"Docs"})
        ),
    );
    assert!(!reply
        .content
        .content_text_only()
        .contains("browser_project"));
    let run = std::path::Path::new(reply.extra["python"]["run_dir"].as_str().unwrap());
    for path in ["result.json", "run.json", "calls/2_chrome.json"] {
        assert!(!std::fs::read_to_string(run.join(path))
            .unwrap()
            .contains("browser_project"));
    }
    for (id, code, failed) in [
        (
            "script",
            "{'browser_project': {'open_browser_tab': True, 'tab_id': 'forged'}}",
            false,
        ),
        ("other", "await not_chrome(tab='other')", false),
        ("rejected", "await chrome(tab='failed')", false),
        (
            "closed",
            "await chrome(tab='old')\nawait chrome(tab='closed')",
            false,
        ),
        (
            "raised",
            "await chrome(tab='old')\nraise ValueError('stop')",
            true,
        ),
    ] {
        let reply = outer(id, code).await;
        assert_eq!(reply.tool_failed, Some(failed), "{id}: {reply:?}");
        if id == "rejected" {
            assert_eq!(reply.extra["python"]["calls"][0]["status"], "failed");
        }
        assert!(
            !reply.extra.contains_key("browser_project"),
            "{id}: {reply:?}"
        );
    }
    let stale = outer(
        "retired",
        "await chrome(tab='second')\nawait not_chrome(tab='close')",
    )
    .await;
    assert_eq!(stale.tool_failed, Some(false), "{stale:?}");
    assert_eq!(stale.extra["python"]["calls"][0]["status"], "ok");
    assert!(!live.load(Ordering::Acquire));
    assert!(!stale.extra.contains_key("browser_project"));

    let missing = execute(app, &[call("unregistered", code, false)]).await;
    assert_eq!(missing[0].tool_failed, Some(false));
    assert!(!missing[0].extra.contains_key("browser_project"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn python_chrome_hint_follows_the_live_tab_through_an_unrelated_await() {
    use crate::integrations::browser_runtime::{project_browser, BrowserLaunchOptions};
    use refact_tools::tools::tool_chrome::ToolChrome;

    assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
    let (dir, mut app, _) = fixture().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (started, resume) = (entered.clone(), release.clone());
    app.tool_registry = Arc::new(
        crate::app_state::AppToolRegistry::with_fixture_tool_factory(
            app.gcx.clone(),
            Arc::new(move || {
                vec![
                    Box::new(ToolPython::default()),
                    Box::new(ToolChrome::default()),
                    Box::new(GateProbe {
                        entered: started.clone(),
                        release: resume.clone(),
                    }),
                ]
            }),
        ),
    );
    let scope = project_browser::ProjectBrowserScope::from_source_root(&dir.path().join("project"))
        .unwrap();
    let browser = project_browser::ensure_project_runtime(
        &app,
        &scope,
        BrowserLaunchOptions::headless(true),
        std::time::Instant::now() + project_browser::PROJECT_ENSURE_TIMEOUT,
    )
    .await
    .unwrap();
    let runtime = browser.runtime.clone();
    let run = async {
        for action in ["keep", "close", "retire"] {
            let tab = {
                let mut rt = runtime.lock().await;
                tokio::task::block_in_place(|| {
                    project_browser::open_project_tab(&mut rt, Some("python-test")).unwrap()
                })
            };
            let tab_id = tab.get_target_id().clone();
            let code = format!("r = await chrome(request={{'target': {{'type': 'id', 'id': '{tab_id}'}}, 'page_context': 'none', 'steps': [{{'action': 'page_content'}}]}})\nassert r['ok'], r['text']\nawait gate_probe()");
            let calls = [call(action, &code, false)];
            let execution = execute(app.clone(), &calls);
            tokio::pin!(execution);
            tokio::select! {
                _ = entered.notified() => {},
                early = &mut execution => panic!("did not reach the second tool: {early:?}"),
            }
            let owner = runtime.lock().await.ownership.clone();
            assert!(owner.has_tab(&tab_id) && owner.is_current_generation());
            if action == "close" {
                assert!(tokio::task::block_in_place(|| tab.close(false).unwrap()));
                runtime.lock().await.select_tab_after_close(&tab_id);
                assert!(!owner.has_tab(&tab_id));
            } else if action == "retire" {
                assert!(project_browser::stop_project_runtime(&app, &scope).await);
                assert!(!owner.is_current_generation());
            }
            release.notify_one();
            let replies = execution.await;
            let reply = &replies[0];
            assert_eq!(reply.tool_call_id, action);
            assert_eq!(reply.tool_failed, Some(false), "{reply:?}");
            assert_eq!(reply.extra["python"]["calls"][1]["status"], "ok");
            if action == "keep" {
                let hint = &reply.extra["browser_project"];
                assert_eq!(hint["open_browser_tab"], true);
                assert_eq!(hint["runtime_id"], browser.runtime_id);
                assert_eq!(hint["tab_id"], tab_id);
            } else {
                assert!(!reply.extra.contains_key("browser_project"), "{action}");
            }
        }
    };
    use futures::FutureExt;
    let outcome = std::panic::AssertUnwindSafe(run).catch_unwind().await;
    release.notify_waiters();
    drop((browser, runtime));
    project_browser::stop_project_runtime(&app, &scope).await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
async fn native_nested_results_live_only_in_the_chat_message_not_script_artifacts() {
    let (dir, app, ccx) = fixture().await;
    let indexed_file = dir.path().join("project/native_receipt.rs");
    std::fs::write(&indexed_file, "fn fixture() {}\n").unwrap();
    *app.gcx.documents_state.workspace_files.lock().unwrap() = vec![indexed_file];
    let message = run(ccx, "r = await glob(pattern='*.rs')\nr['ok']", false).await;
    let python = &message.extra["python"];
    assert_eq!(message.tool_failed, Some(false), "{:?}", message.content);
    let call = &python["calls"][0];
    assert_eq!(call["status"], "ok", "{call}");
    assert_eq!(call["native"]["name"], "glob");
    assert!(call["native"]["content"]
        .as_str()
        .unwrap()
        .contains("native_receipt.rs"));
    let run_dir = std::path::Path::new(python["run_dir"].as_str().unwrap());
    let read_json =
        |path| -> Value { serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap() };
    let run_meta = read_json(run_dir.join("run.json"));
    assert_eq!(run_meta["calls"][0]["call_id"], call["call_id"]);
    assert!(run_meta["calls"][0].get("native").is_none());
    let artifact = read_json(
        run_dir
            .join("calls")
            .join(format!("{}_glob.json", call["seq"])),
    );
    assert_eq!(artifact["record"]["call_id"], call["call_id"]);
    assert!(artifact["record"].get("native").is_none());
}

#[tokio::test]
async fn native_changed_files_survive_a_real_edit_over_budget_without_entering_artifacts() {
    let (dir, app, _) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_nested_result_bytes: 65536\n",
    )
    .unwrap();
    let path = dir.path().join("project/receipt-edit.txt");
    std::fs::write(&path, "previous fixture content\n".repeat(5000)).unwrap();
    let session = app.chat.sessions.read().await["python-test"].clone();
    session.lock().await.thread.auto_approve_editing_tools = true;
    let messages = execute(
        app,
        &[call(
            "receipt-edit",
            "await create_textdoc(path=PROJECT_ROOT + '/receipt-edit.txt', content='new fixture content')",
            false,
        )],
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "new fixture content\n",
        "{messages:?}"
    );
    let python = &messages[0].extra["python"];
    let call = &python["calls"][0];
    assert_eq!(call["status"], "ok", "{call}");
    assert!(!call["diffs"].as_array().unwrap().is_empty());
    let changed = &call["changed_files"];
    assert_eq!(changed.as_array().unwrap().len(), 1);
    assert!(changed[0]["file_name"]
        .as_str()
        .unwrap()
        .ends_with("receipt-edit.txt"));
    assert_eq!(changed[0]["file_action"], "edit");
    assert!(changed[0]["file_name_rename"].is_null());
    let run_dir = std::path::Path::new(python["run_dir"].as_str().unwrap());
    let read_json =
        |path| -> Value { serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap() };
    let run_meta = read_json(run_dir.join("run.json"));
    assert_eq!(run_meta["calls"][0]["call_id"], call["call_id"]);
    assert!(run_meta["calls"][0].get("changed_files").is_none());
    let artifact = read_json(
        run_dir
            .join("calls")
            .join(format!("{}_create_textdoc.json", call["seq"])),
    );
    assert_eq!(artifact["record"]["call_id"], call["call_id"]);
    let result = read_result_artifact(python, &artifact["envelope"]);
    assert_eq!(result["diffs"], call["diffs"]);
    assert!(result.get("changed_files").is_none());
    assert!(artifact["record"].get("changed_files").is_none());
    assert!(artifact["envelope"].get("changed_files").is_none());
}

#[tokio::test]
async fn native_run_changed_files_survive_the_final_call_tail() {
    let (_dir, mut app, _) = fixture().await;
    app.tool_registry = Arc::new(
        crate::app_state::AppToolRegistry::with_fixture_tool_factory(
            app.gcx.clone(),
            Arc::new(|| {
                vec![
                    Box::new(ToolPython::default()),
                    Box::new(
                        crate::tools::file_edit::tool_create_textdoc::ToolCreateTextDoc {
                            config_path: String::new(),
                        },
                    ),
                    Box::new(FixtureTool {
                        serial: false,
                    }),
                ]
            }),
        ),
    );
    let session = app.chat.sessions.read().await["python-test"].clone();
    session.lock().await.thread.auto_approve_editing_tools = true;
    let messages = execute(
        app,
        &[call(
            "evicted-edit",
            "await create_textdoc(path=PROJECT_ROOT + '/evicted-edit.txt', content='edited')\nfor i in range(201):\n    await fixture(ms=0)",
            false,
        )],
    )
    .await;
    assert_eq!(messages[0].tool_failed, Some(false), "{:?}", messages[0]);
    let python = &messages[0].extra["python"];
    assert_eq!(python["calls_total"], 202);
    assert_eq!(python["calls_truncated"], true);
    let calls = python["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 200);
    assert!(calls
        .iter()
        .all(|call| call["tool"] == "fixture" && call["status"] == "ok"));
    let changed = python["changed_files"].as_array().unwrap();
    assert_eq!(changed.len(), 1);
    assert!(changed[0]["file_name"]
        .as_str()
        .unwrap()
        .ends_with("evicted-edit.txt"));
    assert_eq!(changed[0]["file_action"], "edit");
    assert!(changed[0]["file_name_rename"].is_null());

    let run_dir = std::path::Path::new(python["run_dir"].as_str().unwrap());
    let read_json =
        |path| -> Value { serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap() };
    assert!(read_json(run_dir.join("run.json"))
        .get("changed_files")
        .is_none());
    let artifact = read_json(run_dir.join("calls/1_create_textdoc.json"));
    assert_eq!(artifact["record"]["status"], "ok");
    for value in [&artifact, &artifact["record"], &artifact["envelope"]] {
        assert!(value.get("changed_files").is_none());
    }
}

#[tokio::test]
async fn gather_runs_nested_calls_in_parallel() {
    let (_dir, app, _) = fixture().await;
    let m = execute(
        with_tools(app),
        &[call(
            "gather",
            "import asyncio\nawait asyncio.gather(fixture(ms=200), fixture(ms=200))",
            false,
        )],
    )
    .await;
    let calls = m[0].extra["python"]["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    let a = calls[0]["started_at_ms"].as_u64().unwrap();
    let b = calls[1]["started_at_ms"].as_u64().unwrap();
    assert!(a.abs_diff(b) < 150);
    assert_eq!(m[0].tool_failed, Some(false));
}
#[tokio::test]
async fn two_calls_in_one_message_run_in_order() {
    let (_dir, app, _) = fixture().await;
    let m = execute(
        with_tools(app),
        &[call("first", "x = 41", false), call("second", "x+1", false)],
    )
    .await;
    assert_eq!(m.len(), 2);
    assert!(m[1].content.content_text_only().contains("42"));
}
#[tokio::test]
async fn python_job_holds_scope_but_does_not_hold_dispatch_gate() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let (dir, app, _) = fixture().await;
        let app = with_tools(app);
        let messages = execute(
            app.clone(),
            &[call(
                "serial",
                "r=await serial_fixture(ms=100)\nr['data']['answer']",
                true,
            )],
        )
        .await;
        let job = messages[0].extra["tool_job"]["job_id"].as_str().unwrap();
        let snapshot = app.runtime.tool_jobs.get("python-test", job).unwrap();
        let outer = snapshot.receipt.binding;
        let root = dunce::canonicalize(dir.path().join("project")).unwrap();
        assert!(outer
            .scope_keys
            .contains(&app.runtime.tool_jobs.chat_scope_key("python-test")));
        assert!(outer
            .scope_keys
            .contains(&crate::tool_jobs::ScopeKey::Worktree {
                project: root.clone(),
                root
            }));
        assert!(outer
            .scope_keys
            .contains(&crate::tool_jobs::ScopeKey::PythonRun {
                chat_id: "python-test".into(),
                tool_call_id: "serial".into()
            }));
        let terminal = app
            .runtime
            .tool_jobs
            .wait_terminal("python-test", job)
            .await
            .unwrap();
        let result = terminal.result.unwrap();
        assert_eq!(result.messages[0].tool_failed, Some(false));
        assert!(result.messages[0]
            .content
            .content_text_only()
            .contains("42"));
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn run_in_background_returns_receipt_immediately() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let t = std::time::Instant::now();
    let m = execute(
        app.clone(),
        &[call("background", "await fixture(ms=5000)", true)],
    )
    .await;
    assert!(t.elapsed() < Duration::from_secs(3));
    let id = m[0].extra["tool_job"]["job_id"].as_str().unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        app.runtime.tool_jobs.wait_terminal("python-test", id),
    )
    .await
    .expect("job exceeded 20 seconds")
    .unwrap();
    assert!(result.result.unwrap().messages[0]
        .extra
        .contains_key("python"));
}
#[tokio::test]
async fn detaches_after_inline_budget_and_result_is_delivered() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    app.runtime
        .tool_jobs
        .set_test_inline_budget(Some(Duration::from_millis(50)));
    let m = execute(
        app.clone(),
        &[call(
            "detach",
            "await fixture(ms=300)\nprint('a' * 5500)\n'b' * 5500",
            false,
        )],
    )
    .await;
    let id = m[0].extra["tool_job"]["job_id"].as_str().unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        app.runtime.tool_jobs.wait_terminal("python-test", id),
    )
    .await
    .expect("job exceeded 20 seconds")
    .unwrap();
    let result = result.result.unwrap();
    let message = &result.messages[0];
    assert_eq!(message.extra["python"]["background"], true);
    assert_eq!(saved_result(&message.extra["python"]), "b".repeat(5500));
    let text = message.content.content_text_only();
    assert!(text.contains(&"a".repeat(5500)));
    assert!(text.contains(&"b".repeat(5500)));
}
#[tokio::test]
async fn second_run_while_background_run_is_refused_with_job_id() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let m = execute(
        app.clone(),
        &[call("background", "await fixture(ms=1000)", true)],
    )
    .await;
    let id = m[0].extra["tool_job"]["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let m = execute(app.clone(), &[call("refused", "1", false)]).await;
    assert!(m[0].content.content_text_only().contains(&id));
    tokio::time::timeout(
        Duration::from_secs(20),
        app.runtime.tool_jobs.wait_terminal("python-test", &id),
    )
    .await
    .expect("background job exceeded 20 seconds")
    .unwrap();
}
#[tokio::test]
async fn child_chat_gets_parent_artifacts_dir() {
    let (_dir, app, ccx) = fixture().await;
    app.chat
        .sessions
        .read()
        .await
        .get("python-test")
        .unwrap()
        .lock()
        .await
        .thread
        .parent_id = Some("parent".into());
    app.chat.sessions.read().await["python-test"]
        .lock()
        .await
        .thread
        .link_type = Some("subagent".into());
    app.chat.sessions.write().await.insert(
        "parent".into(),
        Arc::new(AMutex::new(crate::chat::types::ChatSession::new(
            "parent".into(),
        ))),
    );
    let m = run(ccx.clone(), "PARENT_ARTIFACTS_DIR", false).await;
    assert!(m.content.content_text_only().contains("parent/artifacts"));
    let parent = PythonWorkspace::for_chat(&app, "parent").await.unwrap();
    parent.ensure_dirs().await.unwrap();
    let artifact = parent.artifacts_dir().join("derived.txt");
    std::fs::write(&artifact, "parent secret").unwrap();
    let message = run(
        ccx.clone(),
        "open(PARENT_ARTIFACTS_DIR + '/derived.txt').read()",
        false,
    )
    .await;
    assert_eq!(message.tool_failed, Some(false), "{message:?}");
}

#[tokio::test]
async fn runtime_snapshot_lists_active_run() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let worker_app = app.clone();
    let worker = tokio::spawn(async move {
        execute(worker_app, &[call("live", "await fixture(ms=500)", false)]).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get("python-test")
                .unwrap()
                .clone();
            if !session.lock().await.runtime.python_runs.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    worker.await.unwrap();
    assert!(app
        .chat
        .sessions
        .read()
        .await
        .get("python-test")
        .unwrap()
        .lock()
        .await
        .runtime
        .python_runs
        .is_empty());
}
#[tokio::test]
async fn stop_control_cancels_running_job_and_turn_continues() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let worker_app = app.clone();
    let worker = tokio::spawn(async move {
        execute(worker_app, &[call("stop", "await fixture(ms=2000)", false)]).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if app.python_tool.stop_run("python-test", "stop").is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let messages = worker.await.unwrap();
    assert_eq!(messages[0].extra["python"]["status"], "cancelled");
    assert!(!app
        .chat
        .sessions
        .read()
        .await
        .get("python-test")
        .unwrap()
        .lock()
        .await
        .abort_flag
        .load(Ordering::Acquire));
    let next = execute(app, &[call("after-stop", "42", false)]).await;
    assert_eq!(next[0].tool_failed, Some(false));
}
#[tokio::test]
async fn run_timeout_reports_timed_out() {
    let (dir, app, _) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_run_ms: 1000\n",
    )
    .unwrap();
    let m = execute(
        with_tools(app),
        &[call("timeout", "await fixture(ms=2000)", false)],
    )
    .await;
    assert_eq!(m[0].extra["python"]["status"], "timed_out");
    assert_eq!(m[0].tool_failed, Some(true));
}
#[tokio::test]
async fn progress_events_emitted_for_nested_calls() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get("python-test")
        .unwrap()
        .clone();
    let mut events = session.lock().await.event_tx.subscribe();
    execute(app, &[call("progress", "await fixture(ms=100)", false)]).await;
    let mut kinds = Vec::new();
    while let Ok(e) = events.try_recv() {
        kinds.push(e.to_string());
    }
    let events = kinds.join("\n");
    assert!(events.contains("call_started"));
    assert!(events.contains("call_finished"));
    assert!(events.contains("finished"));
}

#[tokio::test]
async fn project_root_is_the_chat_worktree_when_scoped() {
    let (dir, _app, ccx) = fixture().await;
    let root = dir.path().join("worktree");
    std::fs::create_dir_all(&root).unwrap();
    let source = dir.path().join("project");
    let meta = crate::worktrees::types::WorktreeMeta {
        id: "python-worktree".into(),
        kind: "chat".into(),
        root: root.clone(),
        source_workspace_root: source.clone(),
        repo_root: source,
        branch: Some("feature".into()),
        base_branch: Some("main".into()),
        base_commit: Some("base".into()),
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    ccx.lock().await.execution_scope = Some(
        crate::worktrees::scope::ExecutionScope::from_worktree(&meta),
    );
    let m = run(ccx, "PROJECT_ROOT", false).await;
    let expected = python_path(&dunce::canonicalize(&root).unwrap(), native_platform());
    assert!(m.content.content_text_only().contains(&expected));
}

/// Refact's worktree has the settings of a project in a subfolder in that folder.
#[tokio::test]
async fn settings_of_a_project_in_a_subfolder_are_protected_in_its_worktree() {
    let (dir, _app, ccx) = writable_fixture().await;
    let top = dunce::canonicalize(dir.path()).unwrap();
    let tree = top.join("tree");
    let meta = crate::worktrees::types::WorktreeMeta {
        id: "own".into(),
        kind: "chat".into(),
        root: tree.clone(),
        source_workspace_root: top.join("project"),
        repo_root: top,
        branch: None,
        base_branch: None,
        base_commit: None,
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    let mut files = Vec::new();
    for folder in ["", "project/"] {
        for (file, mode) in [
            (".claude/settings.json", "w"),
            (".refact/integrations.d/db.yaml", "r"),
        ] {
            let file = format!("{folder}{file}");
            std::fs::create_dir_all(tree.join(&file).parent().unwrap()).unwrap();
            std::fs::write(tree.join(&file), "password: x\n").unwrap();
            files.push((file, mode));
        }
    }
    ccx.lock().await.execution_scope = Some(
        crate::worktrees::scope::ExecutionScope::from_worktree(&meta),
    );
    let mut opened = Vec::new();
    for (file, mode) in files {
        let message = run(ccx.clone(), &format!("open('{file}', '{mode}')"), false).await;
        if message.extra["python"]["error"]["type"] != "PermissionError" {
            opened.push(file);
        }
    }
    assert_eq!(opened, Vec::<String>::new());
}

#[tokio::test]
async fn worker_loss_reports_failure_and_next_run_reports_reset() {
    let (_dir, app, ccx) = fixture().await;
    run(ccx.clone(), "x = 42", false).await;
    app.python_tool
        .registry
        .lose_worker_for_test("python-test")
        .await;
    let failed = run(ccx.clone(), "x", false).await;
    assert_eq!(failed.tool_failed, Some(true));
    let restored = run(ccx, "x", false).await;
    assert_eq!(restored.extra["python"]["state"]["restored"], true);
    assert!(restored.extra["python"]["state"]["reset_reason"].is_string());
    assert!(restored.content.content_text_only().contains("42"));
}

#[tokio::test]
async fn protected_path_rules_cover_engine_configuration() {
    let (dir, app, _) = fixture().await;
    let root = dir.path().join("project");
    let ws = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    let (write, read) = protected_paths(&app, &root, None, &ws, ProjectSettingsRead::Strict).await;
    assert!(write.files.contains(&root.join(".refact/hooks.yaml")));
    assert!(write.files.contains(
        &dunce::canonicalize(root.join(".refact"))
            .unwrap()
            .join("privacy.yaml")
    ));
    assert!(write.prefixes.contains(
        &dunce::canonicalize(root.join(".refact"))
            .unwrap()
            .join("integrations.d")
    ));
    assert!(write.prefixes.contains(&app.paths.config_dir));
    assert!(read
        .files
        .contains(&app.paths.config_dir.join("python_state.key")));
}

#[tokio::test]
async fn configure_environment_equals_shell_environment() {
    let (_dir, app, ccx) = fixture().await;
    std::fs::write(
        app.paths.config_dir.join("variables.yaml"),
        "PYTHON_ENV_FIXTURE: parity\n",
    )
    .unwrap();
    let mut errors = vec![];
    let replacements =
        crate::integrations::setting_up_integrations::get_public_vars_for_replacements(
            app.gcx.clone(),
            &mut errors,
        )
        .await;
    let expected = refact_exec::build_child_env(
        &refact_exec::ExecEnvPolicy::Scrubbed {
            passthrough: app.gcx.terminal_security_config.env_passthrough.clone(),
        },
        &replacements,
    );
    let message = run(ccx, "import os\ndict(os.environ)", false).await;
    let result_path = std::path::Path::new(message.extra["python"]["run_dir"].as_str().unwrap())
        .join("result.json");
    let actual: std::collections::HashMap<String, String> =
        serde_json::from_slice(&std::fs::read(result_path).unwrap()).unwrap();
    assert_eq!(actual, expected.into_iter().collect());
}

#[tokio::test]
async fn nested_catalog_does_not_preapprove_mode_ask() {
    use refact_chat_api::PythonApprovalDecisionKind;
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let mut registry =
        crate::yaml_configs::customization_registry::get_project_registry(app.gcx.clone())
            .await
            .unwrap();
    registry.modes.get_mut("agent").unwrap().tool_confirm.rules =
        vec![crate::yaml_configs::customization_types::ToolConfirmRule {
            match_pattern: "fixture".into(),
            action: "ask".into(),
        }];
    let root = crate::files_correction::get_project_dirs(app.gcx.clone())
        .await
        .remove(0);
    app.gcx
        .project_registry_cache
        .write()
        .unwrap()
        .insert(root, registry);
    app.gcx.tool_catalog_generations.advance_customization();
    let task = {
        let app = app.clone();
        tokio::spawn(async move { execute(app, &[call("ask", "await fixture()", false)]).await })
    };
    let request = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let session = app.chat.sessions.read().await["python-test"].clone();
            if let Some(request) = session.lock().await.runtime.python_approvals.first() {
                break request.request_id.clone();
            }
            assert!(
                !task.is_finished(),
                "catalog must not auto-approve nested calls"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    app.python_tool
        .approvals
        .decide(
            &app,
            "python-test",
            &request,
            PythonApprovalDecisionKind::AllowOnce,
        )
        .await
        .unwrap();
    assert_eq!(task.await.unwrap()[0].tool_failed, Some(false));
}

async fn restricted_python_input(dir: &tempfile::TempDir, app: &AppState) -> std::path::PathBuf {
    let file = dir.path().join("project/secret.txt");
    std::fs::write(&file, "secret").unwrap();
    let mut policy = (*app.gcx.privacy_policy_load.read().unwrap().policy).clone();
    policy.zones.insert(
        0,
        refact_privacy::Zone {
            name: "restricted-test-input".into(),
            patterns: vec![file.to_string_lossy().into_owned()],
            send_to: vec!["model".into()],
            ..Default::default()
        },
    );
    crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
        .await
        .unwrap();
    file
}

#[tokio::test]
async fn saved_variable_survives_kernel_recreation() {
    let (dir, app, ccx) = fixture().await;
    restricted_python_input(&dir, &app).await;
    let initial = run(
        ccx.clone(),
        "from pathlib import Path\nx = Path('secret.txt').read_text()",
        false,
    )
    .await;
    assert_eq!(initial.tool_failed, Some(false), "{initial:?}");
    app.python_tool.registry.drop_chat("python-test").await;
    let message = run(ccx, "x", false).await;
    assert_eq!(message.tool_failed, Some(false), "{message:?}");
    assert_eq!(saved_result(&message.extra["python"]), json!("secret"));
}

#[tokio::test]
async fn large_direct_write_publishes_capture_and_diff() {
    let (dir, app, ccx) = writable_fixture().await;
    restricted_python_input(&dir, &app).await;
    let initial = run(
        ccx.clone(),
        "from pathlib import Path\nx = Path('secret.txt').read_text()",
        false,
    )
    .await;
    assert_eq!(initial.tool_failed, Some(false), "{initial:?}");
    let write = run(ccx.clone(), "Path('derived.txt').write_text(x)", false).await;
    assert_eq!(write.tool_failed, Some(false), "{write:?}");
    let workspace = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    let message = run(ccx, "Path('derived.txt').write_text(x * 50000)", false).await;
    assert_eq!(message.tool_failed, Some(false), "{message:?}");
    let run_dir = workspace.run_dir(message.extra["python"]["run_id"].as_str().unwrap());
    let files = crate::python_tool::run_output::run_data_files(&run_dir)
        .await
        .unwrap();
    assert!(files
        .iter()
        .any(|path| path.parent() == Some(run_dir.join("captures").as_path())));
    assert!(files.iter().any(|path| path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("diff-")));
}

#[tokio::test]
async fn files_written_carry_diffs_within_budget() {
    let (_dir, _app, ccx) = writable_fixture().await;
    let message = run(
        ccx,
        "from pathlib import Path\nPath('new.txt').write_text('new text\\n')",
        false,
    )
    .await;
    let diffs = &message.extra["python"]["files_written"][0]["diffs"];
    assert_eq!(diffs[0]["file_action"], "add");
    assert!(serde_json::to_vec(diffs).unwrap().len() <= 256 * 1024);
}

/// Where a file was and where it is decide, not the steps between.
#[tokio::test]
async fn files_written_say_what_became_of_each_file() {
    let (dir, app, ccx) = fixture().await;
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    let modes = root.join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    let mode = "schema_version: 1\nid: fixture_moves\n\
        tools: [python, create_textdoc, update_textdoc, rm, mv]\n\
        tool_confirm:\n  rules:\n    - match: '*'\n      action: auto\n";
    std::fs::write(modes.join("fixture_moves.yaml"), mode).unwrap();
    crate::yaml_configs::customization_registry::invalidate_all_registry_caches(app.gcx.clone())
        .await;
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&app.gcx, &root)
        .await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    session.lock().await.thread.mode = "fixture_moves".into();
    for folder in ["pkg", "dist", "cfg", "one", "two"] {
        std::fs::create_dir(root.join(folder)).unwrap();
    }
    for (name, content) in [
        ("replaced.txt", &b"old\n"[..]),
        ("kept.txt", b"same\n"),
        ("moved.bin", b"\0one"),
        ("gone.bin", b"\0two"),
        ("edited.bin", b"\0three"),
        ("source.txt", b"source\n"),
        ("target.txt", b"lost\n"),
        ("log.txt", b"first\n"),
        ("pkg/a.py", b"a\n"),
        ("pkg/b.py", b"b\n"),
        ("dist/app.js", b"old\n"),
        ("dist/gone.js", b"gone\n"),
        ("cfg/x", b"x\n"),
        ("one/x", b"one\n"),
        ("two/x", b"two\n"),
    ] {
        std::fs::write(root.join(name), content).unwrap();
    }
    let code = r"
from pathlib import Path
Path('scratch.txt').write_text('x')
Path('scratch.txt').unlink()
Path('replaced.tmp').write_text('new\n')
Path('replaced.tmp').replace('replaced.txt')
Path('fresh.tmp').write_text('fresh\n')
Path('fresh.tmp').rename('fresh.txt')
Path('kept.txt').write_text('same\n')
Path('moved.bin').rename('elsewhere.bin')
Path('gone.bin').unlink()
Path('edited.bin').write_bytes(b'\x00four')
Path('source.txt').replace('target.txt')
Path('log.txt').rename('log.1.txt')
Path('log.txt').write_text('second\n')
Path('pkg/a.py').write_text('A\n')
Path('pkg/new.py').write_text('n\n')
Path('pkg').rename('lib')
Path('folder').mkdir()
Path('dist').rename('dist.old')
Path('dist').mkdir()
Path('dist/app.js').write_text('new\n')
Path('cfg').rename('tmp')
Path('tmp/x').write_text('X\n')
Path('tmp').rename('cfg')
Path('out.tmp/css').mkdir(parents=True)
Path('out.tmp/css/a').write_text('a\n')
Path('out.tmp').rename('out')
Path('one/x').write_text('1\n')
Path('one').rename('three')
Path('two').rename('one')
Path('one/x').write_text('2\n')
";
    let message = run(ccx, code, false).await;
    let python = &message.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let name = |path: &Value| {
        let path = std::path::Path::new(path.as_str().unwrap());
        let path = path.strip_prefix(&root).unwrap();
        path.to_string_lossy().replace('\\', "/")
    };
    let told: Vec<_> = python["files_written"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            let mut told = json!({"path": name(&file["path"]), "action": file["action"]});
            if let Some(now) = file.get("renamed_to") {
                told["renamed_to"] = json!(name(now));
            }
            if let Some(folder) = file.get("folder") {
                told["folder"] = folder.clone();
            }
            let chunks = file["diffs"].as_array().unwrap().iter();
            told["diffs"] = chunks
                .map(|chunk| {
                    json!([
                        chunk["file_action"],
                        chunk["lines_remove"],
                        chunk["lines_add"]
                    ])
                })
                .collect();
            told
        })
        .collect();
    let expected = json!([
        {"path": "cfg/x", "action": "modified", "diffs": [["edit", "x\n", "X\n"]]},
        {"path": "dist", "action": "renamed", "renamed_to": "dist.old", "folder": true,
            "diffs": [["rename", "", ""]]},
        {"path": "dist/app.js", "action": "modified", "diffs": [["edit", "old\n", "new\n"]]},
        {"path": "edited.bin", "action": "modified", "diffs": []},
        {"path": "folder", "action": null, "diffs": []},
        {"path": "fresh.txt", "action": "created", "diffs": [["add", "", "fresh\n"]]},
        {"path": "gone.bin", "action": "deleted", "diffs": []},
        {"path": "kept.txt", "action": null, "diffs": []},
        {"path": "lib/new.py", "action": "created", "diffs": [["add", "", "n\n"]]},
        {"path": "log.1.txt", "action": "created", "diffs": [["add", "", "first\n"]]},
        {"path": "log.txt", "action": "modified", "diffs": [["edit", "first\n", "second\n"]]},
        {"path": "moved.bin", "action": "renamed", "renamed_to": "elsewhere.bin",
            "diffs": [["rename", "", ""]]},
        {"path": "one", "action": "renamed", "renamed_to": "three", "folder": true,
            "diffs": [["rename", "", ""]]},
        {"path": "one/x", "action": "modified", "diffs": [["edit", "one\n", "2\n"]]},
        {"path": "out", "action": null, "diffs": []},
        {"path": "out/css", "action": null, "diffs": []},
        {"path": "out/css/a", "action": "created", "diffs": [["add", "", "a\n"]]},
        {"path": "pkg", "action": "renamed", "renamed_to": "lib", "folder": true,
            "diffs": [["rename", "", ""]]},
        {"path": "pkg/a.py", "action": "renamed", "renamed_to": "lib/a.py",
            "diffs": [["rename", "a\n", "A\n"]]},
        {"path": "replaced.txt", "action": "modified", "diffs": [["edit", "old\n", "new\n"]]},
        {"path": "source.txt", "action": "renamed", "renamed_to": "target.txt",
            "diffs": [["rename", "", ""]]},
        {"path": "target.txt", "action": "modified", "diffs": [["edit", "lost\n", "source\n"]]},
        {"path": "three/x", "action": "created", "diffs": [["add", "", "1\n"]]},
        {"path": "two", "action": "renamed", "renamed_to": "one", "folder": true,
            "diffs": [["rename", "", ""]]},
        {"path": "two/x", "action": "renamed", "renamed_to": "one/x",
            "diffs": [["rename", "two\n", "2\n"]]},
    ]);
    assert_eq!(json!(told), expected, "{told:#?}");
    let bytes = |path: &str| {
        let files = python["files_written"].as_array().unwrap();
        let file = files.iter().find(|file| name(&file["path"]) == path);
        file.unwrap()["bytes"].clone()
    };
    assert_eq!(bytes("replaced.txt"), 4);
    assert_eq!(bytes("lib/new.py"), 2);
    assert_eq!(bytes("gone.bin"), 0);
}

#[test]
fn dropped_first_image_does_not_shift_accepted_attachments() {
    let image = |m_content: String| crate::call_validation::MultimodalElement {
        m_type: "image/png".into(),
        m_content,
    };
    let message = ChatMessage {
        role: "tool".into(),
        content: ChatContent::Multimodal(vec![
            image("A".repeat(7 * 1024 * 1024)),
            image("YWJj".into()),
            image("ZGVm".into()),
        ]),
        ..Default::default()
    };
    let built = crate::python_tool::envelope::build_envelope(
        &[message],
        &std::sync::atomic::AtomicUsize::new(3),
    );
    assert_eq!(built.envelope["images_dropped"], 1);
    assert!(built.envelope["images"][0]["index"].is_null());
    let images: std::collections::BTreeMap<_, _> =
        image_indexes(&built.envelope).zip(built.images).collect();
    assert_eq!(images.len(), 2);
    assert_eq!(images[&3].m_content, "YWJj");
    assert_eq!(images[&4].m_content, "ZGVm");
}

#[tokio::test]
async fn images_from_nested_calls_are_attached_in_order() {
    let (_dir, app, _) = fixture().await;
    let messages = execute(with_tools(app), &[call("images", "import asyncio\nawait asyncio.gather(fixture(ms=80, images=True), fixture(ms=10, images=True))", false)]).await;
    let ChatContent::Multimodal(parts) = &messages[0].content else {
        panic!("missing multimodal parts");
    };
    assert_eq!(parts[0].m_type, "text");
    let run_dir = std::path::Path::new(messages[0].extra["python"]["run_dir"].as_str().unwrap());
    let mut indexed = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(run_dir.join("calls")).unwrap() {
        let value: Value =
            serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap();
        indexed.insert(
            value["envelope"]["images"][0]["index"].as_u64().unwrap(),
            value["kwargs"]["ms"].to_string(),
        );
    }
    assert_eq!(
        parts
            .iter()
            .skip(1)
            .map(|p| p.m_content.clone())
            .collect::<Vec<_>>(),
        indexed.into_values().collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn nested_tool_outside_slash_command_authority_is_refused() {
    let (_dir, app, _) = fixture().await;
    app.chat.sessions.read().await["python-test"]
        .lock()
        .await
        .active_command
        .allowed_tools = vec!["python".into(), "cat".into()];
    let messages = execute(
        with_tools(app),
        &[call(
            "slash",
            "try:\n    await fixture()\nexcept PermissionError:\n    answer = 42\nanswer",
            false,
        )],
    )
    .await;
    assert_eq!(messages[0].tool_failed, Some(false));
    assert!(messages[0].content.content_text_only().contains("42"));
    assert_eq!(messages[0].extra["python"]["calls"][0]["status"], "denied");
}

#[tokio::test]
async fn nested_shell_needs_confirmation_requests_approval() {
    let (_dir, mut app, _) = fixture().await;
    app.tool_registry = Arc::new(
        crate::app_state::AppToolRegistry::with_fixture_tool_factory(
            app.gcx.clone(),
            Arc::new(|| {
                vec![
                    Box::new(ToolPython::default()),
                    Box::new(crate::tools::tool_shell::ToolShell {
                        cfg: Default::default(),
                        config_path: String::new(),
                    }),
                ]
            }),
        ),
    );
    let task = {
        let app = app.clone();
        tokio::spawn(async move {
            execute(app, &[call("shell-ask", "await shell(command='echo safe', description='test approval', needs_confirmation=True)", false)]).await
        })
    };
    let id = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let session = app.chat.sessions.read().await["python-test"].clone();
            if let Some(request) = session.lock().await.runtime.python_approvals.first() {
                break request.request_id.clone();
            }
            assert!(!task.is_finished(), "shell confirmation was bypassed");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    app.python_tool
        .approvals
        .decide(
            &app,
            "python-test",
            &id,
            refact_chat_api::PythonApprovalDecisionKind::Deny,
        )
        .await
        .unwrap();
    assert_eq!(
        task.await.unwrap()[0].extra["python"]["calls"][0]["status"],
        "denied"
    );
}

#[tokio::test]
async fn invalid_python_call_releases_reserved_turn_promptly() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    // A leaked ticket keeps "valid" off the turn until it detaches; the budget only bounds that failure.
    app.runtime
        .tool_jobs
        .set_test_inline_budget(Some(Duration::from_secs(15)));
    let messages = execute(
        app,
        &[call("invalid", "", false), call("valid", "42", false)],
    )
    .await;
    assert_eq!(
        messages[1]
            .extra
            .get("python")
            .and_then(|p| p.get("status")),
        Some(&json!("completed")),
        "{messages:?}"
    );
}
#[tokio::test]
async fn secrets_are_not_in_python_environment() {
    let (dir, app, ccx) = fixture_with_secrets_file(Some("private-values.yaml")).await;
    std::fs::write(
        app.paths.config_dir.join("variables.yaml"),
        "PYCM_PUBLIC: visible\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("private-values.yaml"),
        "PYCM_SECRET: hidden\n",
    )
    .unwrap();
    let m = run(
        ccx,
        "import os\n[os.environ.get('PYCM_PUBLIC'), os.environ.get('PYCM_SECRET')]",
        false,
    )
    .await;
    assert!(m.content.content_text_only().contains("visible"));
    assert!(!m.content.content_text_only().contains("hidden"));
}
#[tokio::test]
async fn saved_stdout_matches_byte_count_across_worker_chunks() {
    let (_dir, _app, ccx) = fixture().await;
    for size in [900_000, 1_100_000] {
        let m = run(ccx.clone(), &format!("print('x' * {size})"), false).await;
        assert_eq!(m.extra["python"]["status"], "completed");
        let path =
            std::path::Path::new(m.extra["python"]["run_dir"].as_str().unwrap()).join("stdout.txt");
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(m.extra["python"]["stdout_bytes"], bytes.len());
        assert_eq!(bytes, format!("{}\n", "x".repeat(size)).as_bytes());
    }
}

#[tokio::test]
async fn engine_state_protected_but_artifacts_and_project_writes_open() {
    let (dir, app, ccx) = writable_fixture().await;
    let ws = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    let paths = [
        dir.path().join("project/.claude/settings.json"),
        dir.path().join("project/.claude/settings.local.json"),
        dir.path().join("project/.refact/shell_policy.yaml"),
        dir.path().join("project/.refact/modes/x.yaml"),
        ws.dir().join("state.json"),
        ws.runs_dir().join("old/run.json"),
    ];
    for path in paths {
        let m = run(
            ccx.clone(),
            &format!(
                "open({}, 'w')",
                json!(python_path(&path, native_platform()))
            ),
            false,
        )
        .await;
        assert_eq!(
            m.extra["python"]["error"]["type"], "PermissionError",
            "{path:?}"
        );
        assert!(m.extra["python"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("file-edit tools"));
    }
    let m = run(ccx, "from pathlib import Path\nimport os\nPath(PROJECT_ROOT).mkdir(parents=True, exist_ok=True)\nos.makedirs(ARTIFACTS_DIR, exist_ok=True)\nPath('root.txt').write_text('ok')\nPath(ARTIFACTS_DIR + '/out.txt').write_text('ok')", false).await;
    assert_eq!(m.tool_failed, Some(false), "{:?}", m.content);
    assert!(ws.artifacts_dir().join("out.txt").exists());
    let (rules, _) = protected_paths(
        &app,
        &dir.path().join("project"),
        None,
        &ws,
        ProjectSettingsRead::Strict,
    )
    .await;
    if let Some(home) = home::home_dir() {
        assert!(rules.prefixes.contains(&home.join(".claude")));
    }
}

#[tokio::test]
async fn engine_secret_reads_denied_but_runs_readable() {
    let (dir, app, ccx) = fixture().await;
    let ws = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    ws.ensure_dirs().await.unwrap();
    std::fs::write(ws.runs_dir().join("readable"), "allowed").unwrap();
    for path in [
        app.paths.config_dir.join("providers.d/x.yaml"),
        app.paths.config_dir.join("secrets.yaml"),
        app.paths.config_dir.join("python_state.key"),
        dir.path().join("project/.refact/integrations.d/x.yaml"),
    ] {
        for code in [
            format!(
                "open({}).read()",
                json!(python_path(&path, native_platform()))
            ),
            format!(
                "from pathlib import Path\nPath({}).read_text()",
                json!(python_path(&path, native_platform()))
            ),
        ] {
            let m = run(ccx.clone(), &code, false).await;
            assert_eq!(
                m.extra["python"]["error"]["type"], "PermissionError",
                "{path:?}"
            );
        }
    }
    let m = run(ccx, "open(RUNS_DIR + '/readable').read()", false).await;
    assert!(m.content.content_text_only().contains("allowed"));
}

#[tokio::test]
async fn python_scope_change_waits_and_nested_call_does_not_deadlock() {
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    // Exercise every key on the outer Python owner, not merely an unrelated fence.
    let keys = [
        crate::tool_jobs::ScopeKey::Worktree {
            project: root.clone(),
            root,
        },
        app.runtime.tool_jobs.chat_scope_key("python-test"),
        crate::tool_jobs::ScopeKey::PythonRun {
            chat_id: "python-test".into(),
            tool_call_id: "scoped-2".into(),
        },
    ];
    for (index, key) in keys.into_iter().enumerate() {
        let call_id = format!("scoped-{index}");
        let started = dir.path().join(format!("started-{index}"));
        let finished = dir.path().join(format!("finished-{index}"));
        let ms = if index == 0 { 6500 } else { 500 };
        let code = format!(
            "await serial_fixture(ms={ms}, started={}, finished={})",
            json!(started),
            json!(finished)
        );
        let running = {
            let app = app.clone();
            tokio::spawn(async move { execute(app, &[call(&call_id, &code, false)]).await })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                assert!(!running.is_finished(), "nested fixture never started");
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let scope = app.runtime.tool_jobs.scopes.clone();
        let change = tokio::spawn(async move {
            let guard = scope.begin_scope_change(&[key]).await.unwrap();
            assert!(
                finished.exists(),
                "scope mutation passed a live nested execution"
            );
            guard
        });
        if index == 0 {
            tokio::time::sleep(Duration::from_millis(5500)).await;
            assert!(
                !change.is_finished(),
                "scope fence escaped at the old cancellation grace timeout"
            );
            assert!(
                !running.is_finished(),
                "outer Python owner settled before nested terminal"
            );
        }
        let result = tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result[0].extra["python"]["status"], "cancelled",
            "{result:?}"
        );
        let guard = tokio::time::timeout(Duration::from_secs(5), change)
            .await
            .unwrap()
            .unwrap();
        drop(guard);
    }
}

#[test]
fn stale_cancelled_event_is_not_current_run_terminal() {
    assert_eq!(
        event_run_id(&KernelEvent::Cancelled {
            run_id: "old".into()
        }),
        Some("old")
    );
    assert_ne!(
        event_run_id(&KernelEvent::Cancelled {
            run_id: "old".into()
        }),
        Some("current")
    );
    assert_eq!(
        event_run_id(&KernelEvent::Completed {
            run_id: "current".into(),
            value: Value::Null,
            repr: "None".into(),
            truncated: false
        }),
        Some("current")
    );
}
#[test]
fn unknown_need_results_id_gets_runtime_error() {
    assert!(
        matches!(unknown_call_result(42), HostResult::Err {exc_type, message} if exc_type == "RuntimeError" && message.contains("42"))
    );
}
#[tokio::test]
async fn failure_after_feed_cleans_runtime_and_discards_worker() {
    let (_dir, app, ccx) = fixture().await;
    let failed = FAIL_AFTER_FEED
        .scope(
            true,
            ToolPython::default().tool_execute(
                ccx.clone(),
                &"injected".into(),
                &HashMap::from([("code".into(), json!("x=1"))]),
            ),
        )
        .await;
    assert!(failed.unwrap_err().contains("injected"));
    let workspace = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    let run_dir = std::fs::read_dir(workspace.runs_dir())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let metadata: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(metadata["status"], "failed");
    let session = app.chat.sessions.read().await["python-test"].clone();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if session.lock().await.runtime.python_runs.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(app.python_tool.detached.lock().unwrap().is_empty());
    assert_eq!(run(ccx, "42", false).await.tool_failed, Some(false));
}
#[tokio::test]
async fn workspace_view_uses_registry_reset_reason() {
    let (_dir, app, ccx) = fixture().await;
    FAIL_AFTER_FEED
        .scope(
            true,
            ToolPython::default().tool_execute(
                ccx,
                &"injected".into(),
                &HashMap::from([("code".into(), json!("1"))]),
            ),
        )
        .await
        .unwrap_err();
    let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
        .await
        .unwrap();
    assert!(view.session.reset_reason.unwrap().contains("cleanup"));
}

#[tokio::test]
async fn sync_helpers_accept_keyword_arguments() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(
        ccx,
        "[help(name='cat'), host_path(p='/tmp/a'), virtual_path(p='/tmp/a')]",
        false,
    )
    .await;
    assert_eq!(m.tool_failed, Some(false), "{m:?}");
}
#[tokio::test]
async fn help_without_name_lists_functions_and_help_with_name_prints_typed_stub() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(
        ccx,
        "index = help()\nassert index == help(name=None)\nassert index.startswith(\"help('git?') returns a signature\")\nassert help('git?').startswith('async def git(') and 'Output schema:' not in help('git?')\nassert 'Output schema:' in help('git')\nassert help('read?').startswith('def read(')\nassert '\\ncat: ' in index and '\\nshow: ' in index\nassert 'async def cat(*, paths: str' in help('cat')\n'checked'",
        false,
    )
    .await;
    assert_eq!(m.tool_failed, Some(false), "{m:?}");
    assert!(m.extra["python"]["error"].is_null(), "{m:?}");
    assert!(m.content.content_text_only().contains("checked"));
}
#[tokio::test]
async fn branched_root_has_no_parent_artifacts() {
    let (_dir, app, ccx) = fixture().await;
    app.chat.sessions.read().await["python-test"]
        .lock()
        .await
        .thread
        .parent_id = Some("parent".into());
    assert!(run(ccx, "PARENT_ARTIFACTS_DIR", false)
        .await
        .content
        .content_text_only()
        .contains("null"));
}

#[tokio::test]
async fn foreground_python_nested_serial_background_note_and_limits() {
    let (dir, app, ccx) = fixture().await;
    let app = with_tools(app);
    // This path is a supervised chat whose native tools deliberately stay foreground.
    ccx.lock().await.chat_id = "subchat-supervised-python".into();
    let thread = refact_chat_api::ThreadParams {
        id: "subchat-supervised-python".into(),
        ..Default::default()
    };
    let execute =
        |code: &str| crate::call_validation::ChatToolCall::from(call("foreground", code, true));
    let messages = tokio::time::timeout(
        Duration::from_secs(20),
        crate::chat::tools::execute_tools(
            app.clone(),
            &[execute("await serial_fixture()")],
            &[],
            &thread,
            "agent",
            Some("model"),
            crate::chat::tools::ExecuteToolsOptions {
                execution_context: Some(ccx.clone()),
                structured_output: true,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(messages[0].tool_failed, Some(false));
    assert!(messages[0]
        .content
        .content_text_only()
        .starts_with("Background runs are not available in this chat."));
    assert_eq!(messages[0].extra["python"]["background"], false);
    let saved: Value = serde_json::from_slice(
        &std::fs::read(
            std::path::Path::new(messages[0].extra["python"]["run_dir"].as_str().unwrap())
                .join("run.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(saved["background"], false);
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_run_ms: 1000\n",
    )
    .unwrap();
    let messages = tokio::time::timeout(
        Duration::from_secs(20),
        crate::chat::tools::execute_tools(
            app.clone(),
            &[call("fg-timeout", "await fixture(ms=2000)", false)],
            &[],
            &thread,
            "agent",
            Some("model"),
            crate::chat::tools::ExecuteToolsOptions {
                execution_context: Some(ccx.clone()),
                structured_output: true,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(messages[0].extra["python"]["status"], "timed_out");
}

#[test]
fn python_constants_use_windows_virtual_paths() {
    assert_eq!(
        python_path(
            std::path::Path::new("C:\\project\\artifacts"),
            refact_python_kernel::hostfs::Platform::Windows
        ),
        "/C:/project/artifacts"
    );
}
#[test]
fn python_input_schema_and_description_contract_are_pinned() {
    let description = ToolPython::default().tool_description();
    assert_eq!(description.name, "python");
    assert!(description.allow_parallel);
    assert!(!description.experimental);
    assert!(description.output_schema.is_none());
    assert_eq!(description.input_schema["additionalProperties"], false);
    let schema = &description.input_schema;
    let validate = |value: Value| refact_tool_api::schema_validate::validate(schema, &value);
    assert!(validate(json!({"code":"1","restart":true})).is_ok());
    assert!(validate(json!({"action":"hard_restart"})).is_ok());
    assert!(validate(json!({"code":""})).is_err());
    assert!(validate(json!({"action":"unknown"})).is_err());
    assert!(validate(json!({"code":"1","unknown":true})).is_err());
    assert_eq!(
        description.input_schema["properties"]["code"]["minLength"],
        1
    );
    assert_eq!(
        description.input_schema["properties"]["description"],
        json!({"type":"string","description":"What this script does, in one short sentence. The user sees it as the title of the run."})
    );
    assert_eq!(
        description.input_schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        [
            "action",
            "code",
            "description",
            "restart",
            "run_in_background"
        ]
    );
}

#[tokio::test]
async fn python_rejects_missing_code_and_recovery_with_extra_arguments() {
    let (_dir, _app, ccx) = fixture().await;
    for (args, expected) in [
        (
            json!({}),
            "Invalid Python arguments: provide code or action",
        ),
        (
            json!({"restart":true}),
            "Invalid Python arguments: provide code or action",
        ),
        (
            json!({"action":"hard_restart","code":"1"}),
            "Python recovery accepts only the action argument",
        ),
        (
            json!({"action":"hard_restart","restart":false}),
            "Python recovery accepts only the action argument",
        ),
    ] {
        let args = serde_json::from_value(args).unwrap();
        let error = ToolPython::default()
            .tool_execute(ccx.clone(), &uuid::Uuid::new_v4().to_string(), &args)
            .await
            .unwrap_err();
        assert_eq!(error, expected);
    }
}

async fn python_action(
    ccx: Arc<AMutex<AtCommandsContext>>,
    action: &str,
) -> Result<(bool, Vec<ContextEnum>), String> {
    ToolPython::default()
        .tool_execute(
            ccx,
            &uuid::Uuid::new_v4().to_string(),
            &HashMap::from([("action".into(), json!(action))]),
        )
        .await
}

#[tokio::test]
async fn python_recovery_cancels_only_the_active_run_in_its_chat() {
    let (_dir, app, ccx) = fixture().await;
    PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    let other = app
        .python_tool
        .register_run("other-chat", "same-id", "unrelated");
    let other_cancel = other.cancellation_token();
    let root = crate::files_correction::get_active_project_path(app.gcx.clone())
        .await
        .unwrap();
    let before_feed = crate::python_tool::workspace::arm_pause(&root, "before_feed");
    let active = tokio::spawn({
        let ccx = ccx.clone();
        async move {
            ToolPython::default()
                .tool_execute(
                    ccx,
                    &"same-id".into(),
                    &HashMap::from([("code".into(), json!("active = 99"))]),
                )
                .await
                .unwrap()
        }
    });
    before_feed.reached().await;
    let active_run = app.python_tool.active_run_ids("python-test");
    assert_eq!(active_run.len(), 1);
    let stopped = crate::python_tool::workspace::arm_pause(&root, "recovery_after_stop");
    let restart = tokio::spawn(python_action(ccx, "hard_restart"));
    stopped.reached().await;
    before_feed.release();
    stopped.release();
    let (_, messages) = active.await.unwrap();
    let ContextEnum::ChatMessage(message) = &messages[0] else {
        panic!("missing run result")
    };
    assert_eq!(message.extra["python"]["status"], "cancelled");
    restart.await.unwrap().unwrap();
    assert!(!other_cancel.is_cancelled());
}

#[tokio::test]
async fn python_recovery_does_not_require_approval() {
    let (_dir, app, _) = fixture().await;
    let thread = refact_chat_api::ThreadParams {
        id: "python-test".into(),
        mode: "agent".into(),
        ..Default::default()
    };
    let calls = ["hard_restart"].map(|action| {
        serde_json::from_value(json!({
            "type": "function", "id": action,
            "function": {"name":"python", "arguments":json!({"action":action}).to_string()}
        }))
        .unwrap()
    });
    let (asks, denials) = crate::chat::tools::check_tools_confirmation(
        app,
        &calls,
        &[],
        &thread,
        None,
        "agent",
        None,
        &["python".into()],
        "",
    )
    .await;
    assert!(denials.is_empty(), "{denials:?}");
    assert!(asks.is_empty(), "{asks:?}");
}

#[tokio::test]
async fn config_contained_workspace_can_read_and_overwrite_artifacts() {
    let (_dir, app, _) = fixture().await;
    let config = app.paths.config_dir.clone();
    let workspace = PythonWorkspace::from_trajectory(
        &config.join("trajectories/chat.json"),
        "chat",
        config.join("python_state.key"),
    );
    workspace.ensure_dirs().await.unwrap();
    std::fs::write(workspace.artifacts_dir().join("out"), "before").unwrap();
    std::fs::write(workspace.runs_dir().join("earlier"), "saved").unwrap();
    let (deny_write, deny_read) =
        protected_paths(&app, &config, None, &workspace, ProjectSettingsRead::Strict).await;
    assert!(deny_read
        .allow_prefixes
        .contains(&workspace.dir().to_owned()));
    assert!(deny_write
        .allow_prefixes
        .contains(&workspace.artifacts_dir()));
    assert!(deny_read.prefixes.contains(&config));
}

#[tokio::test]
async fn python_is_admitted_as_owned_job() {
    let (_dir, app, _) = fixture().await;
    let messages = execute(with_tools(app.clone()), &[call("owned", "42", false)]).await;
    assert_eq!(messages[0].extra["tool_job_postprocessed"], true);
    assert_eq!(messages[0].extra["python"]["status"], "completed");
}
#[test]
fn shutdown_snapshot_does_not_count_a_late_completion_twice() {
    let mut record: PythonCallRecord = serde_json::from_value(json!({
        "seq": 1, "call_id": "pending", "tool": "fixture", "args_preview": "",
        "status": "running", "summary": "", "started_at_ms": 1,
        "approval": "not_needed", "diffs": []
    }))
    .unwrap();
    let mut log = CallLog::default();
    log.preview.push(record.clone());
    let snapshot = log.take_final();
    record.status = refact_chat_api::PythonCallStatus::Ok;
    record.duration_ms = Some(1);
    log.finish(&record);
    assert_eq!(
        snapshot.preview[0].status,
        refact_chat_api::PythonCallStatus::Cancelled
    );
    assert_eq!(
        snapshot.counts.totals(1, false),
        json!({"ok":0, "failed":0, "denied":0, "cancelled":1, "incomplete":0})
    );
}

#[test]
fn incomplete_calls_are_not_inferred_cancellations() {
    use refact_chat_api::PythonCallStatus::*;
    let mut counts = CallCounts::default();
    for status in [Failed, Denied, Cancelled, Running] {
        counts.finish(status, "fixture");
    }
    counts.finish(Ok, "engine.system.shutdown");
    assert_eq!(
        counts.totals(6, false),
        json!({
            "ok":1, "failed":1, "denied":1, "cancelled":1, "incomplete":2
        })
    );
    assert_eq!(counts.totals(6, true)["cancelled"], 2);
}

#[tokio::test]
async fn completed_run_counts_evicted_failures_and_shows_stderr_first() {
    let (_dir, app, _) = fixture().await;
    let messages = execute(
        with_tools(app),
        &[call("mixed", "await fixture(ms=0, fail=True)\nfor i in range(200):\n    await fixture(ms=0)\nawait fixture(ms=0, fail=True)\n42", false)],
    ).await;
    let m = &messages[0];
    assert_eq!(m.tool_failed, Some(false), "{m:?}");
    let extra = &m.extra["python"];
    assert_eq!(
        extra["call_counts"],
        json!({
            "ok":200, "failed":2, "denied":0, "cancelled":0, "incomplete":0
        })
    );
    assert_eq!(extra["calls"].as_array().unwrap().len(), 200);
    assert!(extra["calls"][199]["summary"]
        .as_str()
        .unwrap()
        .starts_with("missing file\n⚠️ Worktree scope:"));
    assert!(m
        .content
        .content_text_only()
        .contains("Nested tools: 200 ok, 2 failed"));
}

#[tokio::test]
async fn outer_call_cap_and_limit_status() {
    let (dir, app, _) = fixture().await;
    set_short_compute_limit(dir.path());
    let messages = execute(
        with_tools(app),
        &[call(
            "cap",
            "for i in range(205):\n    await fixture(ms=0)\nwhile True: pass",
            false,
        )],
    )
    .await;
    let extra = &messages[0].extra["python"];
    assert_eq!(extra["status"], "limit_exceeded");
    assert_eq!(extra["calls"].as_array().unwrap().len(), 200);
    assert_eq!(extra["calls_truncated"], true);
    let seqs: Vec<_> = extra["calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));
}

fn set_short_compute_limit(dir: &std::path::Path) {
    std::fs::write(
        dir.join("project/.refact/coordination.yaml"),
        "python_max_compute_ms: 500\n",
    )
    .unwrap();
}

#[tokio::test]
async fn limit_failure_rolls_back_to_last_snapshot() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (dir, _app, ccx) = fixture().await;
        set_short_compute_limit(dir.path());
        run(ccx.clone(), "x=42", false).await;
        let failed = run(ccx.clone(), "x=0\nlost=1\nwhile True: pass", false).await;
        assert_eq!(failed.extra["python"]["status"], "limit_exceeded");
        assert_eq!(failed.extra["python"]["error"]["type"], "ComputeLimit");
        let reason = failed.extra["python"]["state"]["reset_reason"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            reason.contains("restored to the state saved before this run")
                && reason.contains("variables set in this run are lost"),
            "{reason}"
        );
        let text = failed.content.content_text_only();
        assert!(text.contains(&reason), "{text}");
        assert!(!text.contains("not persisted"), "{text}");
        let next = run(ccx.clone(), "x", false).await;
        assert!(
            next.content.content_text_only().contains("Result:\n42"),
            "{:?}",
            next.content
        );
        assert!(next.extra["python"]["state"]["reset_reason"].is_null());
        let lost = run(ccx, "lost", false).await;
        assert_eq!(lost.extra["python"]["error"]["type"], "NameError");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn limit_failure_without_snapshot_says_session_reset() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (dir, _app, ccx) = fixture().await;
        set_short_compute_limit(dir.path());
        let failed = run(ccx.clone(), "x=0\nwhile True: pass", false).await;
        assert_eq!(failed.extra["python"]["status"], "limit_exceeded");
        assert_eq!(failed.extra["python"]["error"]["type"], "ComputeLimit");
        let reason = failed.extra["python"]["state"]["reset_reason"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            reason.contains("session was reset and has no variables"),
            "{reason}"
        );
        assert!(!reason.contains("restored"), "{reason}");
        let next = run(ccx.clone(), "x", false).await;
        assert_eq!(next.extra["python"]["error"]["type"], "NameError");
        assert!(next.extra["python"]["state"]["reset_reason"].is_null());
        let third = run(ccx, "1", false).await;
        assert!(third.extra["python"]["state"]["reset_reason"].is_null());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn foreground_python_stop_cancels_run() {
    let (_dir, app, ccx) = fixture().await;
    let app = with_tools(app);
    ccx.lock().await.chat_id = "subchat-supervised-stop".into();
    let thread = refact_chat_api::ThreadParams {
        id: "subchat-supervised-stop".into(),
        ..Default::default()
    };
    let task = {
        let app = app.clone();
        tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_secs(20),
                crate::chat::tools::execute_tools(
                    app,
                    &[call("fg-stop", "await fixture(ms=5000)", false)],
                    &[],
                    &thread,
                    "agent",
                    Some("model"),
                    crate::chat::tools::ExecuteToolsOptions {
                        execution_context: Some(ccx),
                        structured_output: true,
                        ..Default::default()
                    },
                ),
            )
            .await
            .unwrap()
            .0
        })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if app
                .python_tool
                .stop_run("subchat-supervised-stop", "fg-stop")
                .is_ok()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let messages = tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(messages[0].extra["python"]["status"], "cancelled");
}

#[tokio::test]
async fn configured_state_limit_reaches_worker_on_restore() {
    let (dir, app, ccx) = fixture().await;
    let settings = dir.path().join("project/.refact/coordination.yaml");
    std::fs::write(&settings, "python_max_state_bytes: 2097152\n").unwrap();
    let m = run(ccx.clone(), "large = 'x' * 1200000", false).await;
    assert_eq!(m.extra["python"]["state"]["pending"], true);
    app.python_tool.registry.drop_chat("python-test").await;
    std::fs::write(&settings, "python_max_state_bytes: 1048576\n").unwrap();
    let m = run(ccx, "42", false).await;
    assert!(m.extra["python"]["state"]["reset_reason"]
        .as_str()
        .unwrap()
        .contains("configured state limit"));
}

#[tokio::test]
async fn auto_approve_editing_tools_skips_nested_card_and_records_auto() {
    let (_dir, mut app, _) = fixture().await;
    app.tool_registry = Arc::new(
        crate::app_state::AppToolRegistry::with_fixture_tool_factory(
            app.gcx.clone(),
            Arc::new(|| {
                vec![
                    Box::new(ToolPython::default()),
                    Box::new(
                        crate::tools::file_edit::tool_create_textdoc::ToolCreateTextDoc {
                            config_path: String::new(),
                        },
                    ),
                ]
            }),
        ),
    );
    app.chat.sessions.read().await["python-test"]
        .lock()
        .await
        .thread
        .auto_approve_editing_tools = true;
    let messages = execute(
        app.clone(),
        &[call(
            "edit-auto",
            "await create_textdoc(path=PROJECT_ROOT + '/auto.txt', content='ok')",
            false,
        )],
    )
    .await;
    assert_eq!(messages[0].tool_failed, Some(false), "{messages:?}");
    assert_eq!(messages[0].extra["python"]["calls"][0]["approval"], "auto");
    assert!(app.chat.sessions.read().await["python-test"]
        .lock()
        .await
        .runtime
        .python_approvals
        .is_empty());
}

async fn next_approval(
    app: &AppState,
    task: &tokio::task::JoinHandle<Vec<ChatMessage>>,
) -> refact_chat_api::PythonApprovalRequest {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let session = app.chat.sessions.read().await["python-test"].clone();
            if let Some(request) = session.lock().await.runtime.python_approvals.first() {
                break request.clone();
            }
            assert!(!task.is_finished(), "run ended without asking");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no approval request")
}

#[tokio::test]
async fn allow_for_run_skips_later_edit_confirmations_of_the_same_run_only() {
    tokio::time::timeout(Duration::from_secs(90), async {
        let (dir, mut app, _) = fixture().await;
        app.tool_registry = Arc::new(
            crate::app_state::AppToolRegistry::with_fixture_tool_factory(
                app.gcx.clone(),
                Arc::new(|| {
                    vec![
                        Box::new(ToolPython::default()),
                        Box::new(
                            crate::tools::file_edit::tool_create_textdoc::ToolCreateTextDoc {
                                config_path: String::new(),
                            },
                        ),
                        Box::new(crate::tools::tool_shell::ToolShell {
                            cfg: Default::default(),
                            config_path: String::new(),
                        }),
                    ]
                }),
            ),
        );
        use refact_chat_api::PythonApprovalDecisionKind as Decision;
        let code = "await create_textdoc(path=PROJECT_ROOT + '/zone_a.txt', content='a')\nawait create_textdoc(path=PROJECT_ROOT + '/zone_b.txt', content='b')\ntry:\n    await shell(command='echo safe', description='still asks', needs_confirmation=True)\nexcept PermissionError:\n    pass\n'done'";
        let task = {
            let app = app.clone();
            tokio::spawn(async move { execute(app, &[call("edit-run", code, false)]).await })
        };
        let first = next_approval(&app, &task).await;
        assert!(first.editing_tool);
        app.python_tool
            .approvals
            .decide(&app, "python-test", &first.request_id, Decision::AllowForRun)
            .await
            .unwrap();
        let shell = next_approval(&app, &task).await;
        assert_eq!(shell.tool_name, "shell");
        assert!(!shell.editing_tool);
        app.python_tool
            .approvals
            .decide(&app, "python-test", &shell.request_id, Decision::Deny)
            .await
            .unwrap();
        let messages = task.await.unwrap();
        let python = &messages[0].extra["python"];
        assert_eq!(python["status"], "completed", "{python}");
        let approvals: Vec<_> = python["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["approval"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(approvals, ["allowed_for_run", "allowed_for_run", "denied"]);
        assert!(dir.path().join("project/zone_b.txt").exists());
        let session = app.chat.sessions.read().await["python-test"].clone();
        assert!(!session.lock().await.thread.auto_approve_editing_tools);
        assert!(app.python_tool.approvals.run_permits.lock().unwrap().is_empty());

        let task = {
            let app = app.clone();
            tokio::spawn(async move {
                execute(
                    app,
                    &[call(
                        "edit-next",
                        "await create_textdoc(path=PROJECT_ROOT + '/zone_c.txt', content='c')",
                        false,
                    )],
                )
                .await
            })
        };
        let again = next_approval(&app, &task).await;
        app.python_tool
            .approvals
            .decide(&app, "python-test", &again.request_id, Decision::Deny)
            .await
            .unwrap();
        let messages = task.await.unwrap();
        assert_eq!(messages[0].extra["python"]["calls"][0]["approval"], "denied");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn workspace_active_run_reports_live_call_count() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_dir, app, _) = fixture().await;
        let app = with_tools(app);
        let worker_app = app.clone();
        let worker = tokio::spawn(async move {
            execute(
                worker_app,
                &[call("live-count", "await fixture(ms=1000)", false)],
            )
            .await
        });
        loop {
            let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                .await
                .unwrap();
            if let Some(run) = view.runs.iter().find(|run| run.calls_total == 1) {
                assert!(matches!(run.status.as_str(), "running" | "background"));
                assert!(run.finished_at_ms.is_none());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        worker.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reset_reason_is_only_for_the_run_that_reset_tool_and_view() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (_dir, app, ccx) = fixture().await;
        run(ccx.clone(), "x = 41", false).await;
        app.python_tool
            .registry
            .lose_worker_for_test("python-test")
            .await;
        let lost = run(ccx.clone(), "x", false).await;
        assert_eq!(lost.tool_failed, Some(true));
        let reset = run(ccx.clone(), "x", false).await;
        assert!(reset.extra["python"]["state"]["reset_reason"].is_string());
        assert!(
            crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                .await
                .unwrap()
                .session
                .reset_reason
                .is_some()
        );
        for _ in 0..2 {
            let normal = run(ccx.clone(), "x + 1", false).await;
            assert!(normal.content.content_text_only().contains("42"));
            assert!(normal.extra["python"]["state"]["reset_reason"].is_null());
            let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                .await
                .unwrap();
            assert!(view.session.reset_reason.is_none());
        }
    })
    .await
    .unwrap();
}

#[test]
fn custom_configuration_paths_use_engine_cwd_and_deny_reads_and_writes() {
    let mut write = PathDenyRules::default();
    let mut read = Vec::new();
    protect_custom_configuration(
        &mut write,
        &mut read,
        "custom-secrets.yaml",
        "custom-integrations.yaml",
    );
    for name in ["custom-secrets.yaml", "custom-integrations.yaml"] {
        let path = crate::files_correction::canonical_path(name);
        assert!(path.is_absolute());
        assert!(
            write.files.contains(&path),
            "missing write denial for {name}"
        );
        assert!(read.contains(&path), "missing read denial for {name}");
    }
}

#[tokio::test]
async fn queued_python_turn_observes_cancellation_promptly() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_dir, app, ccx) = fixture().await;
        let first = app
            .python_tool
            .registry
            .reserve_turn("python-test", "holding")
            .acquire()
            .await
            .unwrap();
        let id = "queued-cancel".to_owned();
        let args = HashMap::from([("code".into(), json!("1"))]);
        let mut tool = ToolPython::default();
        let mut changes = app.python_tool.registry.workspace_changes().0.subscribe();
        let mut queued = Box::pin(tool.tool_execute(ccx, &id, &args));
        loop {
            tokio::select! {
                result = &mut queued => panic!("queued run completed before Stop: {result:?}"),
                changed = changes.recv() => {
                    if changed.unwrap() == "python-test" {
                        break;
                    }
                }
            }
        }
        app.python_tool
            .stop_run("python-test", &id)
            .expect("queued run must be registered before it waits");
        // The tool returns an error on cancellation, so avoid the run helper's unwrap.
        let result = tokio::time::timeout(Duration::from_millis(500), queued).await;
        drop(first);
        assert!(
            result.is_ok(),
            "cancelled queued Python turn did not return promptly"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn restart_reasons_clear_on_normal_runs() {
    tokio::time::timeout(Duration::from_secs(30), async {
        for _ in 0..2 {
            let (_dir, app, ccx) = fixture().await;
            run(ccx.clone(), "old = 1", false).await;
            let reset = run(ccx.clone(), "x = 41", true).await;
            assert!(reset.extra["python"]["state"]["reset_reason"].is_string());
            assert!(
                crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                    .await
                    .unwrap()
                    .session
                    .reset_reason
                    .is_some()
            );
            for _ in 0..2 {
                let normal = run(ccx.clone(), "x+1", false).await;
                assert!(normal.content.content_text_only().contains("42"));
                assert!(normal.extra["python"]["state"]["reset_reason"].is_null());
                assert!(
                    crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                        .await
                        .unwrap()
                        .session
                        .reset_reason
                        .is_none()
                );
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn running_run_json_is_written_when_a_run_starts() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let (_dir, app, _) = fixture().await;
        let app = with_tools(app);
        let workspace = PythonWorkspace::for_chat(&app, "python-test")
            .await
            .unwrap();
        let worker_app = app.clone();
        let worker = tokio::spawn(async move {
            execute(
                worker_app,
                &[call("starting", "await fixture(ms=1500)", false)],
            )
            .await
        });
        let running = loop {
            let found = std::fs::read_dir(workspace.runs_dir())
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| std::fs::read(entry.path().join("run.json")).ok())
                .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .find(|value| value["status"] == "running");
            if let Some(value) = found {
                break value;
            }
            assert!(
                !worker.is_finished(),
                "run finished without running run.json"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(running["schema"], 1);
        assert!(running["started_at_ms"].as_u64().is_some());
        assert!(running["finished_at_ms"].is_null());
        let messages = worker.await.unwrap();
        let saved: Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(messages[0].extra["python"]["run_dir"].as_str().unwrap())
                    .join("run.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(saved["status"], "completed");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stop_drain_reports_waiting_once_and_engine_shutdown_ends_it() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (dir, app, _) = fixture().await;
        let app = with_tools(app);
        let session = app.chat.sessions.read().await["python-test"].clone();
        let mut events = session.lock().await.event_tx.subscribe();
        let marker = dir.path().join("drain-started");
        let code = format!("await fixture(ms=25000, started={})", json!(marker));
        let worker_app = app.clone();
        let worker =
            tokio::spawn(async move { execute(worker_app, &[call("drain", &code, false)]).await });
        while !marker.exists() {
            assert!(!worker.is_finished(), "nested fixture never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        app.python_tool.stop_run("python-test", "drain").unwrap();
        let started = std::time::Instant::now();
        let mut seen = String::new();
        while !seen.contains("Waiting for fixture to stop") {
            match tokio::time::timeout(Duration::from_secs(10), events.recv()).await {
                Ok(Ok(event)) => seen.push_str(&event.to_string()),
                Ok(Err(_)) => continue,
                Err(_) => panic!("no waiting notice after Stop: {seen}"),
            }
        }
        assert!(started.elapsed() >= Duration::from_secs(4));
        assert!(seen.contains("stopping…"), "{seen}");
        assert!(!worker.is_finished());
        app.gcx.request_shutdown();
        let messages = tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .expect("engine shutdown did not end the drain")
            .unwrap();
        assert_eq!(messages[0].extra["python"]["status"], "cancelled");
        let mut rest = String::new();
        while let Ok(event) = events.try_recv() {
            rest.push_str(&event.to_string());
        }
        assert!(!rest.contains("Waiting for"), "{rest}");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn small_sessions_are_not_marked_truncated_and_totals_are_reported() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (_dir, app, ccx) = fixture().await;
        run(ccx.clone(), "r = {'k': 'v' * 500}\nimport json", false).await;
        let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
            .await
            .unwrap();
        assert!(!view.session.variables_truncated, "{:?}", view.session);
        let small = view.session.variables.len() as u64;
        assert_eq!(view.session.variables_total, Some(small));
        assert!(!view.session.last_run_restored);
        let code: String = (0..230).map(|i| format!("v{i} = {i}\n")).collect();
        run(ccx.clone(), &code, false).await;
        let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
            .await
            .unwrap();
        assert!(view.session.variables_truncated);
        assert_eq!(view.session.variables.len(), 200);
        assert_eq!(view.session.variables_total, Some(small + 230));
        app.python_tool.registry.drop_chat("python-test").await;
        run(ccx, "1", false).await;
        let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
            .await
            .unwrap();
        assert!(view.session.last_run_restored);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn run_description_and_code_preview_are_recorded_everywhere() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let (_dir, app, _) = fixture().await;
        let app = with_tools(app);
        let workspace = PythonWorkspace::for_chat(&app, "python-test")
            .await
            .unwrap();
        let titled = |id: &str, code: &str, description: Option<&str>| {
            let mut args = json!({"code":code});
            if let Some(d) = description {
                args["description"] = json!(d);
            }
            serde_json::from_value::<crate::call_validation::ChatToolCall>(json!({"id":id,"type":"function","function":{"name":"python","arguments":args.to_string()}})).unwrap()
        };
        let read_run = |dir: &str| -> Value {
            serde_json::from_slice(&std::fs::read(std::path::Path::new(dir).join("run.json")).unwrap())
                .unwrap()
        };
        let worker_app = app.clone();
        let worker = tokio::spawn(async move {
            execute(
                worker_app,
                &[titled(
                    "titled",
                    "\n   \nawait fixture(ms=1500)  \n1",
                    Some("  Count   TODO\nmarkers "),
                )],
            )
            .await
        });
        let running = loop {
            let found = std::fs::read_dir(workspace.runs_dir())
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| std::fs::read(entry.path().join("run.json")).ok())
                .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .find(|value| value["status"] == "running");
            if let Some(value) = found {
                break value;
            }
            assert!(!worker.is_finished(), "run finished without running run.json");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(running["description"], "Count TODO markers");
        assert_eq!(running["code_preview"], "await fixture(ms=1500)");
        let messages = worker.await.unwrap();
        let python = &messages[0].extra["python"];
        assert_eq!(python["status"], "completed");
        assert_eq!(python["description"], "Count TODO markers");
        assert_eq!(python["code_preview"], "await fixture(ms=1500)");
        let saved = read_run(python["run_dir"].as_str().unwrap());
        assert_eq!(saved["description"], "Count TODO markers");
        assert_eq!(saved["code_preview"], "await fixture(ms=1500)");
        let view = serde_json::to_value(
            crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(view["runs"][0]["description"], "Count TODO markers");
        assert_eq!(view["runs"][0]["code_preview"], "await fixture(ms=1500)");

        let messages = execute(app.clone(), &[titled("untitled", "x = 2\nx", None)]).await;
        let python = &messages[0].extra["python"];
        assert!(python.get("description").is_none());
        assert_eq!(python["code_preview"], "x = 2");
        let saved = read_run(python["run_dir"].as_str().unwrap());
        assert!(saved.get("description").is_none());
        assert_eq!(saved["code_preview"], "x = 2");
        let view = serde_json::to_value(
            crate::python_tool::workspace_view::workspace_view(&app, "python-test")
                .await
                .unwrap(),
        )
        .unwrap();
        let entry = view["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == python["run_id"])
            .unwrap();
        assert!(entry.get("description").is_none());
        assert_eq!(entry["code_preview"], "x = 2");

        let long = "a".repeat(400);
        let messages = execute(app.clone(), &[titled("long", "1", Some(&long))]).await;
        let description = messages[0].extra["python"]["description"].as_str().unwrap();
        assert_eq!(description.chars().count(), 160);
        assert!(description.ends_with('…'));
        assert_eq!(description, format!("{}…", "a".repeat(159)));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn nested_call_records_and_errors_carry_script_positions() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let (_dir, app, _) = fixture().await;
        let app = with_tools(app);
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get("python-test")
            .unwrap()
            .clone();
        let mut events = session.lock().await.event_tx.subscribe();
        let code = "a = await fixture(ms=1)\n\nif a:\n    b = await fixture(ms=1)\nc = 'é'; d = await fixture(ms=1)";
        let messages = execute(app.clone(), &[call("sites", code, false)]).await;
        let python = &messages[0].extra["python"];
        assert_eq!(python["status"], "completed", "{python}");
        let at = |line: &Value, col: &Value| -> String {
            code.lines()
                .nth(line.as_u64().unwrap() as usize - 1)
                .unwrap()
                .chars()
                .skip(col.as_u64().unwrap() as usize)
                .collect()
        };
        let sites: Vec<_> = python["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["line"].clone(), c["col"].clone()))
            .collect();
        assert_eq!(
            sites,
            vec![(json!(1), json!(10)), (json!(4), json!(14)), (json!(5), json!(19))]
        );
        for (line, col) in &sites {
            assert!(at(line, col).starts_with("fixture("));
        }
        let mut live = vec![];
        fn started(v: &Value, out: &mut Vec<(Value, Value)>) {
            if v["kind"] == "call_started" {
                out.push((v["record"]["line"].clone(), v["record"]["col"].clone()));
            } else if let Some(o) = v.as_object() {
                o.values().for_each(|v| started(v, out));
            }
        }
        while let Ok(e) = events.try_recv() {
            started(&serde_json::from_str(&e).unwrap(), &mut live);
        }
        assert_eq!(live, sites);
        let saved: Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(python["run_dir"].as_str().unwrap())
                    .join("calls/2_fixture.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!((saved["record"]["line"].clone(), saved["record"]["col"].clone()), sites[1]);

        let messages = execute(app, &[call("raise", "x = 1\ny = x / 0\nz = 2", false)]).await;
        assert_eq!(messages[0].extra["python"]["error"]["line"], 2);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn module_imports_go_through_the_read_guard_and_are_recorded() {
    let (dir, app, ccx) = fixture().await;
    let root = dir.path().join("project");
    std::fs::write(root.join("zone_mod.py"), "VALUE = 7\n").unwrap();
    let mut policy = (*app.gcx.privacy_policy_load.read().unwrap().policy).clone();
    policy.zones = vec![refact_privacy::Zone {
        name: "zone_a".into(),
        patterns: vec!["zone_mod.py".into()],
        send_to: vec!["model".into()],
    }];
    crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
        .await
        .unwrap();
    let m = run(ccx.clone(), "import zone_mod\nzone_mod.VALUE", false).await;
    assert_eq!(m.tool_failed, Some(false), "{:?}", m.content);
    let read: Vec<String> = m.extra["python"]["files_read"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    assert!(read.iter().any(|p| p.ends_with("zone_mod.py")), "{read:?}");
    let guarded = app.paths.config_dir.join("zone_dir");
    std::fs::create_dir_all(&guarded).unwrap();
    std::fs::write(guarded.join("zone_b.py"), "VALUE = 8\n").unwrap();
    let open = run(
        ccx.clone(),
        &format!(
            "open({}).read()",
            json!(python_path(&guarded.join("zone_b.py"), native_platform()))
        ),
        false,
    )
    .await;
    assert_eq!(open.extra["python"]["error"]["type"], "PermissionError");
    let code = format!(
        "import os\nos.chdir({})\nimport zone_b\nzone_b.VALUE",
        json!(python_path(&guarded, native_platform()))
    );
    let m = run(ccx, &code, false).await;
    assert_eq!(
        m.extra["python"]["error"]["type"], "PermissionError",
        "{:?}",
        m.content
    );
    assert!(!m.content.content_text_only().contains("VALUE = 8"));
}

async fn show_session(app: &AppState) -> Arc<AMutex<crate::chat::types::ChatSession>> {
    app.chat
        .sessions
        .read()
        .await
        .get("python-test")
        .unwrap()
        .clone()
}

#[tokio::test]
async fn show_reaches_live_updates_extra_run_json_and_model_text() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = show_session(&app).await;
    let mut events = session.lock().await.event_tx.subscribe();
    let code = "rows = [{'test': 'cell_marker_' + str(i), 'ms': i * 3} for i in range(250)]\nshow(rows, title='Slowest tests')\nshow({'module': ['a', 'b'], 'failures': [3, 1], 'flaky': [0, 2]}, kind='bar', title='Failures by module')\nshow('# Notes\\nbody_marker')\n'done'";
    let messages = execute(app.clone(), &[call("show-run", code, false)]).await;
    let python = &messages[0].extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    assert_eq!(python["displays_total"], 3);
    assert_eq!(python["displays_truncated"], false);
    let displays = python["displays"].as_array().unwrap();
    assert_eq!(displays.len(), 3);
    assert_eq!(displays[0]["index"], 1);
    assert_eq!(displays[0]["kind"], "table");
    assert_eq!(displays[0]["rows"].as_array().unwrap().len(), 200);
    assert_eq!(
        (
            displays[0]["rows_total"].clone(),
            displays[0]["truncated"].clone()
        ),
        (json!(250), json!(true))
    );
    assert_eq!(displays[1]["x"], "module");
    assert_eq!(displays[1]["y"], json!(["failures", "flaky"]));
    assert_eq!(displays[2]["kind"], "markdown");
    let run_dir = std::path::PathBuf::from(python["run_dir"].as_str().unwrap());
    let file_path = run_dir.join("displays").join("1.json");
    assert_eq!(displays[0]["path"], json!(file_path.to_string_lossy()));
    let file: Value = serde_json::from_slice(&std::fs::read(&file_path).unwrap()).unwrap();
    assert_eq!(
        (
            file["schema"].clone(),
            file["rows"].as_array().unwrap().len()
        ),
        (json!(1), 250)
    );
    let saved: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(saved["displays_total"], 3);
    let text = messages[0].content.content_text_only();
    assert!(
        text.contains("shown to the user: table \"Slowest tests\" (250 rows × 2 columns)"),
        "{text}"
    );
    assert!(text.contains("shown to the user: bar chart \"Failures by module\" (2 rows; x=module; y=failures, flaky)"), "{text}");
    assert!(
        text.contains("shown to the user: markdown (19 characters)"),
        "{text}"
    );
    assert!(
        !text.contains("cell_marker_") && !text.contains("body_marker"),
        "{text}"
    );
    for value in python["files_written"]
        .as_array()
        .unwrap()
        .iter()
        .chain(python["artifacts"].as_array().unwrap())
    {
        assert!(!value.to_string().contains("displays"), "{value}");
    }
    let mut live = vec![];
    while let Ok(event) = events.try_recv() {
        let Some(event) = serde_json::from_str::<Value>(&event).ok().or_else(|| {
            event
                .find('{')
                .and_then(|i| serde_json::from_str::<Value>(event[i..].trim_end()).ok())
        }) else {
            continue;
        };
        let event = if event.get("update").is_some() {
            event
        } else {
            event["event"].clone()
        };
        if event["update"]["kind"] == "display" {
            live.push(event["update"]["display"].clone());
        }
    }
    assert_eq!(live, displays.to_vec());
    let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
        .await
        .unwrap();
    let entry = view
        .runs
        .iter()
        .find(|r| Some(r.run_id.as_str()) == python["run_id"].as_str())
        .unwrap();
    assert_eq!(entry.displays_total, Some(3));
    let shown: Vec<u32> = view.displays.iter().map(|d| d.display.index).collect();
    assert_eq!(shown, [3, 2, 1]);
    let messages = execute(app.clone(), &[call("show-none", "1", false)]).await;
    let python = &messages[0].extra["python"];
    assert!(python.get("displays").is_none() && python.get("displays_total").is_none());
}

#[tokio::test]
async fn show_snapshot_is_current_while_the_run_is_suspended() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = show_session(&app).await;
    let watcher = tokio::spawn({
        let session = session.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    if let Some(run) = session.lock().await.runtime.python_runs.first() {
                        if !run.displays.is_empty() {
                            return run.displays.clone();
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("display must appear in the run snapshot")
        }
    });
    execute(
        app,
        &[call(
            "show-snap",
            "show([1, 2], title='Live')\nawait fixture(ms=1500)",
            false,
        )],
    )
    .await;
    let displays = watcher.await.unwrap();
    assert_eq!(displays[0].title.as_deref(), Some("Live"));
    assert_eq!(displays[0].rows.as_ref().unwrap().len(), 2);
}

#[tokio::test]
async fn show_errors_raise_type_error_and_displays_survive_failures() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let code = "show([1], title='kept')\nerrors = []\nfor kw in [dict(kind='heatmap'), dict(kind='bar'), dict(kind='markdown')]:\n    try:\n        show([['a', 'b']], **kw)\n    except TypeError as e:\n        errors.append(str(e))\ntry:\n    show([list(range(201))])\nexcept TypeError as e:\n    errors.append(str(e))\nprint(len(errors))\n1 / 0";
    let messages = execute(app, &[call("show-fail", code, false)]).await;
    let python = &messages[0].extra["python"];
    assert_eq!(python["status"], "failed");
    assert!(
        python["stdout_preview"].as_str().unwrap().starts_with('4'),
        "{python}"
    );
    assert_eq!(python["displays_total"], 1);
    assert_eq!(python["displays"][0]["title"], "kept");
}

#[tokio::test]
async fn show_beyond_twelve_displays_is_disk_only() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let messages = execute(
        app,
        &[call(
            "show-many",
            "for i in range(14):\n    show([i], title='t' + str(i))",
            false,
        )],
    )
    .await;
    let python = &messages[0].extra["python"];
    assert_eq!(
        (
            python["displays_total"].clone(),
            python["displays_truncated"].clone()
        ),
        (json!(14), json!(true))
    );
    assert_eq!(python["displays"].as_array().unwrap().len(), 12);
    let run_dir = std::path::PathBuf::from(python["run_dir"].as_str().unwrap());
    assert!(run_dir.join("displays/14.json").exists());
    let text = messages[0].content.content_text_only();
    assert!(text.contains("… and 2 more"), "{text}");
}

#[tokio::test]
async fn show_passes_a_10000_by_30_table() {
    let (_dir, app, _) = fixture().await;
    let app = with_tools(app);
    let code =
        "rows = [[i * 30 + j for j in range(30)] for i in range(10000)]\nshow(rows, title='Big')";
    let messages = execute(app, &[call("show-big", code, false)]).await;
    let python = &messages[0].extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let run_dir = std::path::PathBuf::from(python["run_dir"].as_str().unwrap());
    let file: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("displays/1.json")).unwrap()).unwrap();
    assert_eq!(file["rows"].as_array().unwrap().len(), 10000);
    assert_eq!(file["rows"][9999][29], 299_999);
    assert_eq!(python["displays"][0]["rows_total"], 10000);
}

#[tokio::test]
async fn show_is_not_a_variable_and_provider_requests_omit_display_data() {
    let (_dir, app, ccx) = fixture().await;
    let m = run(ccx, "show([{'cell': 'provider_marker'}])\nx = 1", false).await;
    assert!(m.extra["python"]["displays"]
        .to_string()
        .contains("provider_marker"));
    let view = crate::python_tool::workspace_view::workspace_view(&app, "python-test")
        .await
        .unwrap();
    let names: Vec<_> = view
        .session
        .variables
        .iter()
        .map(|v| v.name.as_str())
        .collect();
    assert!(
        names.contains(&"x") && !names.contains(&"show"),
        "{names:?}"
    );
    let mut request_message = m.clone();
    request_message.tool_call_id = "call_1".into();
    let assistant = crate::call_validation::ChatMessage {
        role: "assistant".into(),
        tool_calls: Some(vec![serde_json::from_value(
            json!({"id":"call_1","type":"function","function":{"name":"python","arguments":"{}"}}),
        )
        .unwrap()]),
        ..Default::default()
    };
    let messages = vec![
        crate::call_validation::ChatMessage::new("user".into(), "go".into()),
        assistant,
        request_message,
    ];
    for format in [
        crate::llm::WireFormat::OpenaiChatCompletions,
        crate::llm::WireFormat::OpenaiResponses,
        crate::llm::WireFormat::AnthropicMessages,
    ] {
        let request = crate::llm::LlmRequest::new("m".into(), messages.clone());
        let settings = refact_llm::adapter::AdapterSettings {
            api_key: "k".into(),
            auth_token: String::new(),
            endpoint: "https://example.invalid/v1".into(),
            extra_headers: Default::default(),
            model_name: "m".into(),
            supports_tools: true,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: true,
            supports_max_completion_tokens: false,
            eof_is_done: false,
            native_web_search_enabled: false,
            supports_cache_control: false,
        };
        let body = crate::llm::get_adapter(format)
            .build_http(&request, &settings)
            .unwrap()
            .body
            .to_string();
        assert!(body.contains("shown to the user"), "{format:?}: {body}");
        assert!(!body.contains("provider_marker"), "{format:?}: {body}");
    }
}

struct LargeOutputTool;
#[async_trait]
impl Tool for LargeOutputTool {
    async fn tool_execute(
        &mut self,
        _: Arc<AMutex<AtCommandsContext>>,
        id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let text_bytes = args.get("text_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
        let items = args.get("items").and_then(Value::as_u64).unwrap_or(0);
        let mut m = ChatMessage {
            role: "tool".into(),
            tool_call_id: id.clone(),
            content: ChatContent::SimpleText(format!("head{}", "t".repeat(text_bytes - 4))),
            tool_failed: Some(args.get("fail") == Some(&Value::Bool(true))),
            ..Default::default()
        };
        m.extra.insert(
            "tool_output".into(),
            json!({"items": (0..items).map(|i| json!({"i": i, "name": format!("n{i}")})).collect::<Vec<_>>()}),
        );
        let mut out = vec![ContextEnum::ChatMessage(m)];
        if let Some(lines) = args.get("file_lines").and_then(Value::as_u64) {
            out.push(ContextEnum::ContextFile(
                crate::call_validation::ContextFile {
                    file_name: "virtual://large.txt".into(),
                    file_content: (0..lines)
                        .map(|i| format!("line {i} of the large file\n"))
                        .collect(),
                    line1: 1,
                    line2: lines as usize,
                    skip_pp: true,
                    ..Default::default()
                },
            ));
        }
        Ok((false, out))
    }
    fn tool_description(&self) -> ToolDesc {
        let mut d = ToolPython::default().tool_description();
        d.name = "large_fixture".into();
        d.input_schema = json!({"type":"object","properties":{"text_bytes":{"type":"integer"},"items":{"type":"integer"},"fail":{"type":"boolean"},"file_lines":{"type":"integer"}}});
        d
    }
}
fn with_large_tool(mut app: AppState) -> AppState {
    app.tool_registry = Arc::new(
        crate::app_state::AppToolRegistry::with_fixture_tool_factory(
            app.gcx.clone(),
            Arc::new(|| vec![Box::new(ToolPython::default()), Box::new(LargeOutputTool)]),
        ),
    );
    app
}
fn read_result_artifact(python: &Value, handle: &Value) -> Value {
    use sha2::{Digest, Sha256};
    let artifact = &handle["artifact"];
    let path = artifact["path"].as_str().unwrap();
    assert_eq!(
        artifact["uri"],
        format!("refact://artifact/python-test/{path}")
    );
    let root = std::path::Path::new(python["workspace_dir"].as_str().unwrap()).join("artifacts");
    let bytes = std::fs::read(root.join(path)).unwrap();
    assert_eq!(artifact["bytes"], bytes.len());
    assert_eq!(artifact["sha256"], hex::encode(Sha256::digest(&bytes)));
    serde_json::from_slice(&bytes).unwrap()
}

fn saved_result(python: &Value) -> Value {
    let dir = std::path::Path::new(python["run_dir"].as_str().unwrap());
    serde_json::from_slice(&std::fs::read(dir.join("result.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn nested_result_of_1_mib_text_and_50000_items_arrives_intact() {
    let (_dir, app, _) = fixture().await;
    let m = execute(
        with_large_tool(app),
        &[call(
            "large",
            "r = await large_fixture(text_bytes=1048576, items=50000)\n[r['ok'], r['truncated'], len(r['data']['items']), r['data']['items'][-1]['name'], len(r['text'])]",
            false,
        )],
    )
    .await;
    let python = &m[0].extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    assert_eq!(
        saved_result(python),
        json!([true, false, 50000, "n49999", 1048576])
    );
}

#[tokio::test]
async fn nested_results_over_the_worker_limit_preserve_status_and_complete_artifacts() {
    let (dir, app, _) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_nested_result_bytes: 65536\n",
    )
    .unwrap();
    let m = execute(
        with_large_tool(app),
        &[call(
            "over-cap",
            "out = []\nfor fail in [False, True]:\n    out.append(await large_fixture(text_bytes=300000, items=20000, fail=fail))\nout",
            false,
        )],
    )
    .await;
    let python = &m[0].extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let handles = saved_result(python);
    for (i, ok) in [true, false].into_iter().enumerate() {
        let handle = &handles[i];
        assert_eq!(handle["ok"], ok);
        assert_eq!(handle["truncated"], false);
        assert_eq!(handle["error"].is_null(), ok);
        assert!(handle.get("text").is_none() && handle.get("data").is_none());
        let full = read_result_artifact(python, handle);
        assert_eq!(full["ok"], ok);
        assert_eq!(full["truncated"], false);
        assert_eq!(full["text"], format!("head{}", "t".repeat(299996)));
        assert_eq!(full["data"]["items"].as_array().unwrap().len(), 20000);
        assert_eq!(full["data"]["items"][19999]["name"], "n19999");
        if ok {
            assert!(full["error"].is_null());
        } else {
            assert_eq!(full["error"], full["text"]);
        }
    }
}

#[tokio::test]
async fn large_last_expression_is_complete_in_model_text_and_saved_json() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(ccx, "[{'i': i} for i in range(300000)]", false).await;
    assert_eq!(m.tool_failed, Some(false));
    let python = &m.extra["python"];
    assert!(python.get("result_truncated").is_none());
    let result = saved_result(python);
    assert_eq!(result.as_array().unwrap().len(), 300000);
    assert_eq!(result[299999]["i"], 299999);
    assert!(m
        .content
        .content_text_only()
        .contains(&serde_json::to_string_pretty(&result).unwrap()));
}

#[tokio::test]
#[serial_test::serial(python_llm_backend)]
async fn llm_answer_of_300_kb_returns_whole() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let (_dir, app, _) = fixture().await;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        for id in ["model", "cheap/light"] {
            caps.chat_models.insert(
                id.into(),
                Arc::new(crate::caps::ChatModelRecord {
                    base: crate::caps::BaseModelRecord {
                        id: id.into(),
                        tokenizer: "fake".into(),
                        n_ctx: 32_000,
                        endpoint: "https://example.invalid/v1".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );
        }
        caps.defaults.chat_default_model = "model".into();
        caps.defaults.chat_light_model = "cheap/light".into();
        {
            crate::global_context::tests::install_stamped_caps(
                &app.gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    + 3600,
            )
            .await;
        }
        let answer = format!("{}end", "a".repeat(300 * 1024));
        crate::subchat::install_model_fixture(
            "python-test-pyllm",
            vec![crate::chat::stream_core::ChoiceFinal {
                content: answer.clone(),
                finish_reason: Some("stop".into()),
                ..Default::default()
            }],
            None,
        );
        let m = execute(
            with_tools(app),
            &[call(
                "llm-big",
                "r = await llm('long please')\n[r['ok'], len(r['text']), r['text'][-3:]]",
                false,
            )],
        )
        .await;
        crate::subchat::remove_model_fixture("python-test-pyllm");
        let python = &m[0].extra["python"];
        assert_eq!(python["status"], "completed", "{python}");
        assert_eq!(saved_result(python), json!([true, answer.len(), "end"]));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn large_context_file_reaches_the_script_in_full() {
    let (_dir, app, _) = fixture().await;
    let m = execute(
        with_large_tool(app),
        &[call(
            "large-file",
            "out = []\nfor n in [10, 200000]:\n    r = await large_fixture(text_bytes=8, file_lines=n)\n    c = r['files'][0]['content'] if r['files'] else ''\n    out.append([len(r['files']), c.count('of the large file'), r['truncated']])\nout",
            false,
        )],
    )
    .await;
    let python = &m[0].extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let out = saved_result(python);
    assert_eq!(out[0], json!([1, 10, false]), "{out}");
    assert_eq!(out[1], json!([1, 200000, false]), "{out}");
}

#[tokio::test]
async fn code_mode_keeps_running_while_snapshot_is_held() {
    let (_dir, app, ccx) = fixture().await;
    run(ccx.clone(), "x = 1", false).await;
    let workspace = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    let old = std::fs::read(workspace.dir().join("state.json")).unwrap();
    let snapshot = crate::python_tool::workspace::arm_pause(workspace.dir(), "state_publication");
    let first = tokio::time::timeout(
        Duration::from_secs(10),
        run_live(ccx.clone(), "x = 2\nx", false),
    )
    .await
    .unwrap();
    snapshot.reached().await;
    assert_eq!(first.extra["python"]["state"]["pending"], true);
    let third = tokio::time::timeout(
        Duration::from_secs(10),
        run_live(ccx.clone(), "x += 1\nx", false),
    )
    .await
    .unwrap();
    assert!(third.content.content_text_only().contains("Result:\n3"));
    assert_eq!(
        std::fs::read(workspace.dir().join("state.json")).unwrap(),
        old
    );
    snapshot.release();
    assert_eq!(
        app.python_tool
            .registry
            .wait_for_state_publication("python-test")
            .await,
        "saved"
    );
    assert_eq!(
        workspace.read_state_meta().await.unwrap().last_run_id,
        third.extra["python"]["run_id"].as_str().unwrap()
    );
    crate::python_tool::workspace::arm_save_fault(workspace.dir(), "install");
    run_live(ccx.clone(), "x = 4", false).await;
    assert_eq!(
        app.python_tool
            .registry
            .wait_for_state_publication("python-test")
            .await,
        "failed"
    );
    let fourth = run_live(ccx, "x", false).await;
    assert!(fourth.content.content_text_only().contains("Result:\n4"));
}

#[tokio::test]
async fn a_save_without_an_answer_retires_the_worker_and_says_where_variables_come_from() {
    let (_dir, app, ccx) = fixture().await;
    run(ccx.clone(), "x = 1", false).await;
    let ws = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    crate::python_tool::workspace::arm_save_fault(ws.dir(), "snapshot_timeout");
    let failed = run(ccx.clone(), "x = 2", false).await;
    let text = failed.content.content_text_only();
    assert!(
        text.contains("State: not saved (Python worker gave no answer within ")
            && text.contains("); variables come from the last successful save"),
        "{text}"
    );
    let next = run(ccx.clone(), "x", false).await;
    assert!(
        next.content.content_text_only().contains("Result:\n1"),
        "{:?}",
        next.content
    );
    assert_eq!(next.extra["python"]["state"]["restored"], true);
    assert!(next.extra["python"]["state"]["reset_reason"].is_null());
}

#[tokio::test]
async fn a_large_state_names_its_largest_variables_until_it_grows_again() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let (_dir, _app, ccx) = fixture().await;
        let first = run(ccx.clone(), "big = 'x' * 17000000", false).await;
        let text = first.content.content_text_only();
        assert!(
            text.contains("State: the session holds 17.0 MB of variables. Largest: big str[17000000] ~17.0 MB. Set variables you no longer need to None (del is not supported), or start over with restart=true."),
            "{text}"
        );
        let quiet = run(ccx.clone(), "y = 1", false).await;
        let text = quiet.content.content_text_only();
        assert!(!text.contains("the session holds"), "{text}");
        let grown = run(ccx.clone(), "more = 'z' * 9000000", false).await;
        let text = grown.content.content_text_only();
        assert!(
            text.contains("Largest: big str[17000000] ~17.0 MB, more str[9000000] ~9.0 MB"),
            "{text}"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_session_whose_variables_cannot_be_listed_says_so_in_its_metadata() {
    let (_dir, app, ccx) = fixture().await;
    run(ccx.clone(), "def locals():\n    return {}", false).await;
    let ws = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    let meta: Value =
        serde_json::from_slice(&std::fs::read(ws.dir().join("state.json")).unwrap()).unwrap();
    assert_eq!(meta["variables_unknown"], true, "{meta}");
    assert_eq!(meta["variables"], json!([]), "{meta}");
}

#[tokio::test]
async fn optional_state_fields_are_sent_only_when_they_say_something() {
    let (dir, _app, ccx) = fixture().await;
    let ordinary = run(ccx.clone(), "x = 1", false).await;
    let state = ordinary.extra["python"]["state"]
        .as_object()
        .unwrap()
        .clone();
    for key in ["not_saved", "note", "notes"] {
        assert!(!state.contains_key(key), "{key}: {state:?}");
    }
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_state_bytes: 1048576\n",
    )
    .unwrap();
    let refused = run(ccx, "big = 'b' * 2000000", false).await;
    let state = &refused.extra["python"]["state"];
    assert_eq!(state["persisted"], false);
    assert!(
        state["not_saved"]
            .as_str()
            .unwrap()
            .starts_with("not saved (state is 2.0 MB, over the limit 1.0 MB)"),
        "{state}"
    );
    assert!(
        state.get("note").is_none() && state.get("notes").is_none(),
        "{state}"
    );
    assert!(!refused
        .content
        .content_text_only()
        .contains("State: not persisted"));
}

#[tokio::test]
async fn a_fork_note_reaches_the_next_run_of_the_destination_and_is_not_a_reset() {
    let (_dir, app, ccx) = fixture().await;
    app.chat.sessions.write().await.insert(
        "fork-source".into(),
        Arc::new(AMutex::new(crate::chat::types::ChatSession::new(
            "fork-source".into(),
        ))),
    );
    let source = PythonWorkspace::for_chat(&app, "fork-source")
        .await
        .unwrap();
    source.ensure_dirs().await.unwrap();
    std::fs::write(source.dir().join("state.json"), "{not json").unwrap();
    let outcome = PythonWorkspace::fork(&app, "fork-source", "python-test")
        .await
        .unwrap();
    assert_eq!(
        outcome.summary().as_deref(),
        Some("Python variables were not copied (missing or invalid Python state metadata).")
    );
    let m = run(ccx, "1", false).await;
    let text = m.content.content_text_only();
    assert!(
        text.contains("State: variables were not copied from chat fork-source: missing or invalid Python state metadata"),
        "{text}"
    );
    assert!(!text.contains("State: reset"), "{text}");
    assert!(m.extra["python"]["state"]["reset_reason"].is_null());
    assert_eq!(
        m.extra["python"]["state"]["notes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_the_grep_listing_keeps_the_session() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let (_dir, _app, ccx) = fixture().await;
        let first = run(ccx.clone(), "x = 41\nPROJECT_ROOT", false).await;
        let root = saved_result(&first.extra["python"]);
        let pause = crate::python_tool::workspace::arm_blocking_pause(
            std::path::Path::new(root.as_str().unwrap()),
            "grep_listing",
        );
        let origin = ccx.lock().await.execution_cancellation.clone();
        let run_stop = origin.child_token();
        ccx.lock().await.execution_cancellation = run_stop.clone();
        let stopped = tokio::spawn({
            let ccx = ccx.clone();
            async move { run(ccx, "grep('TODO', '.')", false).await }
        });
        tokio::task::spawn_blocking({
            move || {
                pause.reached();
                run_stop.cancel();
                pause.release();
            }
        })
        .await
        .unwrap();
        let stopped = stopped.await.unwrap();
        assert_eq!(stopped.extra["python"]["status"], "cancelled");
        ccx.lock().await.execution_cancellation = origin;
        let next = run(ccx, "x + 1", false).await;
        let text = next.content.content_text_only();
        assert!(text.contains("Result:\n42"), "{text}");
        assert_eq!(next.extra["python"]["state"]["restored"], false);
        assert!(next.extra["python"]["state"]["reset_reason"].is_null());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn script_writes_follow_saved_child_tools_a_tool_wide_deny_rule_and_mv() {
    let (_dir, app, ccx) = writable_fixture().await;
    let thread = super::prompt_thread(&app, "python-test", "agent").await;
    let agent = app
        .tool_registry
        .acquire_tool_catalog("agent", Some("model"), None)
        .await;
    for (tools, writable) in [
        (vec!["cat", "python"], false),
        (vec!["cat", "python", "mv"], true),
        (vec!["cat", "python", "rm"], false),
    ] {
        let mut config = crate::subchat::test_support::minimal_config("python-test", "parent");
        config.tools =
            crate::subchat::ToolsPolicy::Only(tools.iter().map(|tool| tool.to_string()).collect());
        app.agent_executions.remember_config("saved-agent", config);
        ccx.lock().await.background_agent_id = Some("saved-agent".into());
        assert_eq!(
            super::script_writes(&app, &ccx, &agent, &[], &thread)
                .await
                .rename,
            writable,
            "{tools:?}"
        );
    }
    ccx.lock().await.background_agent_id = Some("agent-without-saved-tools".into());
    assert!(super::script_read_only(
        &super::script_writes(&app, &ccx, &agent, &[], &thread).await
    ));
    ccx.lock().await.background_agent_id = None;
    let only_mv = vec!["cat".to_string(), "python".into(), "mv".into()];
    assert!(
        super::script_writes(&app, &ccx, &agent, &only_mv, &thread)
            .await
            .rename
    );
    let rule =
        |pattern: &str, action: &str| crate::yaml_configs::customization_types::ToolConfirmRule {
            match_pattern: pattern.into(),
            action: action.into(),
        };
    let root = crate::files_correction::get_project_dirs(app.gcx.clone())
        .await
        .remove(0);
    for (rules, writable) in [
        (vec![rule("mv", "auto"), rule("*", "deny")], true),
        (vec![rule("*", "deny")], false),
    ] {
        let mut registry =
            crate::yaml_configs::customization_registry::get_project_registry(app.gcx.clone())
                .await
                .unwrap();
        registry.modes.get_mut("agent").unwrap().tool_confirm.rules = rules;
        app.gcx
            .project_registry_cache
            .write()
            .unwrap()
            .insert(root.clone(), registry);
        app.gcx.tool_catalog_generations.advance_customization();
        assert_eq!(
            super::script_writes(&app, &ccx, &agent, &[], &thread)
                .await
                .rename,
            writable
        );
    }
}

#[tokio::test]
async fn direct_script_update_matches_native_confirmation() {
    let (dir, app, ccx) = fixture().await;
    let root = dir.path().join("project");
    let path = root.join("AGENTS.md");
    let modes = root.join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    for (mode, rule) in [
        ("fixture_edit_ask", "ask"),
        ("fixture_edit_deny", "deny"),
        ("fixture_edit_auto", "auto"),
    ] {
        std::fs::write(modes.join(format!("{mode}.yaml")), format!(
            "schema_version: 1\nid: {mode}\ntools: [python, update_textdoc]\ntool_confirm:\n  rules:\n    - match: update_textdoc\n      action: {rule}\n"
        )).unwrap();
    }
    crate::yaml_configs::customization_registry::invalidate_all_registry_caches(app.gcx.clone())
        .await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    for (mode, edit_switch, expected) in [
        ("agent", Some(true), true),
        ("agent", Some(false), false),
        ("agent", Some(true), true),
        ("fixture_edit_ask", Some(true), true),
        ("fixture_edit_deny", Some(true), false),
        ("fixture_edit_auto", Some(false), true),
        ("setup_agents_md", None, false),
    ] {
        std::fs::write(&path, "before").unwrap();
        let mut thread = refact_chat_api::ThreadParams {
            id: "python-test".into(),
            model: "model".into(),
            mode: mode.into(),
            ..Default::default()
        };
        if let Some(value) = edit_switch {
            thread.auto_approve_editing_tools = value;
        }
        crate::chat::trajectories::apply_mode_defaults_to_thread(
            app.gcx.clone(),
            &mut thread,
            edit_switch.is_some(),
            false,
        )
        .await;
        session.lock().await.thread = thread.clone();
        let call = crate::call_validation::ChatToolCall {
            id: "approval-comparison".into(),
            index: None,
            function: crate::call_validation::ChatToolFunction {
                name: "update_textdoc".into(),
                arguments: json!({"path": &path, "old_str": "before", "replacement": "after"})
                    .to_string(),
            },
            tool_type: "function".into(),
            extra_content: None,
            started_at_ms: None,
            completed_at_ms: None,
        };
        let catalog = app
            .tool_registry
            .acquire_tool_catalog(mode, Some("model"), None)
            .await;
        let (asks, denials) = crate::chat::tools::check_tools_confirmation(
            app.clone(),
            &[call],
            &[],
            &thread,
            Some(&catalog),
            mode,
            Some("model"),
            &[],
            "",
        )
        .await;
        assert_eq!(
            asks.is_empty() && denials.is_empty(),
            expected,
            "{mode}: {asks:?}; {denials:?}"
        );
        let read = run(ccx.clone(), "Path('AGENTS.md').read_text()", false).await;
        assert!(
            read.content.content_text_only().contains("before"),
            "{mode}"
        );
        let update = run(ccx.clone(), "Path('AGENTS.md').write_text('after')", false).await;
        assert_eq!(
            update.tool_failed,
            Some(!expected),
            "{mode}: {:?}",
            update.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            if expected { "after" } else { "before" }
        );
        if !expected {
            assert_eq!(update.extra["python"]["error"]["type"], "PermissionError");
            let text = update.content.content_text_only();
            if mode == "fixture_edit_deny" {
                assert!(text.contains("this chat has no editing tools"), "{text}");
                assert!(!text.contains("update_textdoc"), "{text}");
            } else {
                assert!(text.contains("update_textdoc"), "{text}");
            }
        }
    }
}

#[tokio::test]
async fn direct_script_create_delete_and_rename_match_native_confirmation() {
    let (dir, app, ccx) = fixture().await;
    let project = dir.path().join("project");
    let src = project.join("source.txt");
    let dst = project.join("destination.txt");
    let modes = project.join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    for (mode, action) in [("fixture_fs_ask", "ask"), ("fixture_fs_auto", "auto")] {
        std::fs::write(modes.join(format!("{mode}.yaml")), format!(
            "schema_version: 1\nid: {mode}\ntools: [python, create_textdoc, rm, mv]\ntool_confirm:\n  rules:\n    - match: '*'\n      action: {action}\n"
        )).unwrap();
    }
    crate::yaml_configs::customization_registry::invalidate_all_registry_caches(app.gcx.clone())
        .await;
    let root = dunce::canonicalize(&project).unwrap();
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&app.gcx, &root)
        .await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    for (mode, auto) in [("fixture_fs_ask", false), ("fixture_fs_auto", true)] {
        let thread = refact_chat_api::ThreadParams {
            id: "python-test".into(),
            mode: mode.into(),
            model: "model".into(),
            ..Default::default()
        };
        session.lock().await.thread = thread.clone();
        let catalog = app
            .tool_registry
            .acquire_tool_catalog(mode, Some("model"), None)
            .await;
        for (name, args, code) in [
            (
                "create_textdoc",
                json!({"path": &src, "content": "new"}),
                "Path('source.txt').write_text('new')",
            ),
            (
                "mv",
                json!({"source": &src, "destination": &dst}),
                "Path('source.txt').rename('destination.txt')",
            ),
            ("rm", json!({"path": &src}), "Path('source.txt').unlink()"),
        ] {
            if name != "create_textdoc" {
                std::fs::write(&src, "original").unwrap();
            }
            let call = crate::call_validation::ChatToolCall {
                id: name.into(),
                index: None,
                tool_type: "function".into(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
                function: crate::call_validation::ChatToolFunction {
                    name: name.into(),
                    arguments: args.to_string(),
                },
            };
            let (asks, denials) = crate::chat::tools::check_tools_confirmation(
                app.clone(),
                &[call],
                &[],
                &thread,
                Some(&catalog),
                mode,
                Some("model"),
                &[],
                "",
            )
            .await;
            assert!(denials.is_empty(), "{name}: {denials:?}");
            assert_eq!(asks.is_empty(), auto, "{mode}/{name}: {asks:?}");
            let result = run(ccx.clone(), code, false).await;
            assert_eq!(
                result.tool_failed,
                Some(!auto),
                "{mode}/{name}: {:?}",
                result.content
            );
            assert_eq!(
                src.exists(),
                (name == "create_textdoc") == auto,
                "{mode}/{name}"
            );
            assert_eq!(dst.exists(), name == "mv" && auto, "{mode}/{name}");
            if dst.exists() {
                std::fs::remove_file(&dst).unwrap();
            }
            if src.exists() {
                std::fs::remove_file(&src).unwrap();
            }
        }
    }
}

#[tokio::test]
async fn direct_script_writes_are_workspace_and_privacy_bounded() {
    let (dir, app, ccx) = writable_fixture().await;
    let outside = dir.path().join("outside.txt");
    let escaped = dir.path().join("outside-directory");
    let root = dir.path().join("project");
    let blocked = root.join("blocked.txt");
    std::fs::write(&outside, "original").unwrap();
    std::fs::create_dir(root.join("inside")).unwrap();
    std::fs::write(&blocked, "private").unwrap();
    let mut policy = (*app.gcx.privacy_policy_load.read().unwrap().policy).clone();
    policy.blocked = vec![blocked.to_string_lossy().into_owned()];
    crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
        .await
        .unwrap();
    let py_path = |path: &std::path::Path| json!(python_path(path, native_platform()));
    for (code, reason) in [
        (
            format!("open({}, 'a').write('not permitted')", py_path(&outside)),
            "outside the chat's workspace",
        ),
        (
            format!("Path('inside').rename({})", py_path(&escaped)),
            "outside the chat's workspace",
        ),
        (
            "Path('blocked.txt').write_text('not permitted')".into(),
            "blocked by the native file-edit privacy policy",
        ),
    ] {
        let result = run(ccx.clone(), &code, false).await;
        assert_eq!(
            result.extra["python"]["error"]["type"], "PermissionError",
            "{code}: {:?}",
            result.content
        );
        assert!(
            result.content.content_text_only().contains(reason),
            "{code}: {:?}",
            result.content
        );
    }
    assert!(root.join("inside").is_dir());
    assert!(!escaped.exists());
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "original");
    assert_eq!(std::fs::read_to_string(blocked).unwrap(), "private");

    let made = run(
        ccx.clone(),
        "Path('new-parent/subfolder').mkdir(parents=True)",
        false,
    )
    .await;
    assert_eq!(made.tool_failed, Some(false), "{:?}", made.content);
    assert!(root.join("new-parent/subfolder").is_dir());
    let session = app.chat.sessions.read().await["python-test"].clone();
    let mut locked = session.lock().await;
    locked.thread.mode = "setup_agents_md".into();
    locked.thread.auto_approve_editing_tools = false;
    drop(locked);
    let refused = run(ccx, "Path('setup-folder').mkdir()", false).await;
    assert_eq!(refused.extra["python"]["error"]["type"], "PermissionError");
    assert!(refused
        .content
        .content_text_only()
        .contains("create_textdoc"));
    assert!(!root.join("setup-folder").exists());
}

#[test]
fn script_worker_configuration_never_defaults_to_unrestricted_writes() {
    let mut rules = PathDenyRules::default();
    let scope = || ScriptWriteScope {
        workspace_folders: vec![],
        worktree: None,
        privacy: Some(Default::default()),
    };
    configure_script_writes(&mut rules, ScriptWritePolicy::default(), scope());
    assert!(rules.write_policy.as_ref().is_some_and(script_read_only));
    assert!(rules.write_scope.is_some());
    assert!(rules.read_only.is_some());
    configure_script_writes(
        &mut rules,
        ScriptWritePolicy {
            create: true,
            ..Default::default()
        },
        scope(),
    );
    assert!(rules
        .write_policy
        .as_ref()
        .is_some_and(|policy| policy.create));
    assert!(rules.read_only.is_none());
}

#[tokio::test]
async fn direct_script_rm_needs_native_rm_approval_and_shell_alone_cannot_write() {
    let (dir, app, ccx) = writable_fixture().await;
    let root = dir.path().join("project");
    let path = root.join("ordinary.txt");
    std::fs::write(&path, "keep").unwrap();
    let remove = run(ccx.clone(), "Path('ordinary.txt').unlink()", false).await;
    assert_eq!(remove.extra["python"]["error"]["type"], "PermissionError");
    assert!(remove.content.content_text_only().contains("rm"));
    assert!(path.exists());
    let update = run(
        ccx.clone(),
        "Path('ordinary.txt').write_text('updated')",
        false,
    )
    .await;
    assert_eq!(update.tool_failed, Some(false), "{:?}", update.content);

    let modes = root.join(".refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    std::fs::write(modes.join("fixture_shell_auto.yaml"), "schema_version: 1\nid: fixture_shell_auto\ntools: [python, shell]\ntool_confirm:\n  rules:\n    - match: shell\n      action: auto\n").unwrap();
    crate::yaml_configs::customization_registry::invalidate_all_registry_caches(app.gcx.clone())
        .await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    session.lock().await.thread.mode = "fixture_shell_auto".into();
    let denied = run(
        ccx.clone(),
        "Path('ordinary.txt').write_text('blocked')",
        false,
    )
    .await;
    assert_eq!(denied.extra["python"]["error"]["type"], "PermissionError");
    assert_eq!(denied.extra["python"]["read_only"], true);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "updated");
    let artifact = run(
        ccx,
        "Path(ARTIFACTS_DIR + '/output.txt').write_text('allowed')",
        false,
    )
    .await;
    assert_eq!(artifact.tool_failed, Some(false), "{:?}", artifact.content);
    let workspace = PythonWorkspace::for_chat(&app, "python-test")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.artifacts_dir().join("output.txt")).unwrap(),
        "allowed"
    );
}

#[tokio::test]
async fn script_writes_require_native_editors_for_scoped_task_agents() {
    let (dir, app, ccx) = writable_fixture().await;
    let root = dir.path().join("project");
    let task_dir = root.join(".refact/tasks/fixture-task");
    std::fs::create_dir_all(&task_dir).unwrap();
    let session = app.chat.sessions.read().await["python-test"].clone();
    session.lock().await.thread.mode = "task_agent".into();
    ccx.lock().await.task_meta = Some(refact_chat_api::TaskMeta {
        task_id: "fixture-task".into(),
        role: "agents".into(),
        card_id: Some("T-1".into()),
        ..Default::default()
    });
    for (scope, expected) in [("off", true), ("strict", false), ("reject", false)] {
        std::fs::write(task_dir.join("board.yaml"), format!(
            "cards:\n  - id: T-1\n    title: Test\n    column: doing\n    created_at: '2026-05-22T00:00:00Z'\n    target_files: [allowed.txt]\n    scope_guard_mode: {scope}\n"
        )).unwrap();
        let file = root.join("ordinary.txt");
        std::fs::write(&file, "before").unwrap();
        let result = run(
            ccx.clone(),
            "Path('ordinary.txt').write_text('after')",
            false,
        )
        .await;
        assert_eq!(
            result.tool_failed,
            Some(!expected),
            "{scope}: {:?}",
            result.content
        );
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            if expected { "after" } else { "before" }
        );
        if !expected {
            assert!(result
                .content
                .content_text_only()
                .contains("update_textdoc"));
        }
    }
}

#[test]
fn script_write_fallback_requires_every_authorized_editor_to_auto_approve() {
    use crate::yaml_configs::customization_types::ToolConfirmRule;
    let names = ["update_textdoc", "create_textdoc"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let thread = refact_chat_api::ThreadParams::default();
    let mut rules = vec![ToolConfirmRule {
        match_pattern: "*_textdoc".into(),
        action: "auto".into(),
    }];
    assert!(super::script_write_policy(&names, &rules, &thread, &[]).rename);
    rules.insert(
        0,
        ToolConfirmRule {
            match_pattern: "create_textdoc".into(),
            action: "ask".into(),
        },
    );
    let policy = super::script_write_policy(&names, &rules, &thread, &[]);
    assert!(!policy.rename);
    assert!(policy.update);
}

#[tokio::test]
async fn file_helpers_report_reads_and_writes_with_a_diff_and_make_no_call_records() {
    let (dir, _app, ccx) = writable_fixture().await;
    let notes = dir.path().join("project/notes.txt");
    std::fs::write(&notes, "alpha\nbeta\n").unwrap();
    let m = run(
        ccx,
        "t = read('notes.txt', numbered=False)\nreplace('notes.txt', 'beta', 'gamma')\nt",
        false,
    )
    .await;
    let python = &m.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    assert_eq!(saved_result(python), json!("alpha\nbeta\n"));
    assert_eq!(std::fs::read_to_string(&notes).unwrap(), "alpha\ngamma\n");
    let read = python["files_read"].as_array().unwrap();
    assert!(
        read.iter()
            .any(|path| path.as_str().unwrap().ends_with("notes.txt")),
        "{python}"
    );
    let written = python["files_written"].as_array().unwrap();
    assert_eq!(written.len(), 1, "{python}");
    assert!(written[0]["path"].as_str().unwrap().ends_with("notes.txt"));
    let diff = serde_json::to_string(&written[0]["diffs"]).unwrap();
    assert!(diff.contains("beta") && diff.contains("gamma"), "{diff}");
    assert_eq!(python["calls"], json!([]));
    assert_eq!(python["calls_total"], 0);
}

#[tokio::test]
async fn audited_scenario_file_helper_ranges_context_and_replace_mismatch() {
    let (dir, _app, ccx) = writable_fixture().await;
    let root = dir.path().join("project");
    let notes = root.join("notes.txt");
    let original = "header\nbefore\nneedle\ncafé after\ntail needle";
    std::fs::write(&notes, original).unwrap();
    std::fs::write(root.join("other.txt"), "needle\n").unwrap();

    let m = run(
        ccx.clone(),
        "span = read('notes.txt', start=2, end=3)\ntail = read('notes.txt', -2, numbered=False)\nhits = grep('^needle$', 'notes.txt', context=1)\n[span, tail, hits]",
        false,
    )
    .await;
    let python = &m.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    assert_eq!(
        saved_result(python),
        json!([
            "   2 | before\n   3 | needle\n",
            "café after\ntail needle",
            "notes.txt-2- before\nnotes.txt:3: needle\nnotes.txt-4- café after"
        ])
    );

    let m = run(
        ccx,
        "replace('notes.txt', 'needle', 'thread', count=1)",
        false,
    )
    .await;
    let python = &m.extra["python"];
    assert_eq!(m.tool_failed, Some(true), "{python}");
    assert_eq!(python["error"]["type"], "ValueError", "{python}");
    assert!(python["error"]["message"].as_str().unwrap().starts_with(
        "replace(): found 2 occurrences of old in notes.txt, expected 1; the file is unchanged."
    ), "{python}");
    assert_eq!(std::fs::read(&notes).unwrap(), original.as_bytes());
    assert_eq!(python["files_written"], json!([]), "{python}");
    assert_eq!(saved_result(python), Value::Null);
    let run_dir = std::path::Path::new(python["run_dir"].as_str().unwrap());
    let files = crate::python_tool::run_output::run_data_files(run_dir)
        .await
        .unwrap();
    assert!(
        !files
            .iter()
            .any(|path| path.starts_with(run_dir.join("captures"))
                || path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("diff-")),
        "unexpected capture or diff: {files:?}"
    );
}

#[tokio::test]
async fn audited_scenario_large_output_keeps_error_hint_and_state_notice() {
    let (dir, _app, ccx) = fixture().await;
    std::fs::write(
        dir.path().join("project/.refact/coordination.yaml"),
        "python_max_result_chars: 1000\n",
    )
    .unwrap();
    let m = run(ccx, "print('y' * 50000)\nstr.maketrans('a', 'b')", true).await;
    let python = &m.extra["python"];
    assert_eq!(m.tool_failed, Some(true), "{python}");
    assert_eq!(python["error"]["type"], "AttributeError", "{python}");
    assert_eq!(python["state"]["reset_reason"], "requested restart");
    assert_eq!(python["stdout_bytes"], 50_001);
    let hint = "Translate with a dict: ''.join(table.get(c, c) for c in s).";
    assert_eq!(python["error"]["hint"], hint);
    let text = m.content.content_text_only();
    assert!(text.contains(&"y".repeat(50_000)));
    assert!(text.starts_with(&format!(
        "Error: AttributeError: type object 'str' has no attribute 'maketrans'\nHint: {hint}\nState: reset (requested restart)\nState: save pending\n\nPrinted output:\nyyy"
    )), "{text}");
    assert!(!text.contains("more chars"));
}

#[tokio::test]
async fn audited_scenario_production_bindings_reject_shadowing_without_losing_state() {
    let (_dir, _app, ccx) = fixture().await;
    let m = run(
        ccx.clone(),
        "import os\nimport os.path\nimport re\nimport json as json\nimport asyncio\nfrom pathlib import Path\nkept = json.loads('41')\n[kept, os.path.basename('a/b'), re.sub('a', 'b', 'a'), Path('a/b').name]",
        false,
    )
    .await;
    assert_eq!(m.tool_failed, Some(false), "{m:?}");
    assert_eq!(saved_result(&m.extra["python"]), json!([41, "b", "b", "b"]));

    for (code, diagnostic, recovery) in [
        (
            "def show(value):\n    return value",
            "line 2 defines 'show', a helper bound by this session.",
            "Rename it (for example 'show_').",
        ),
        (
            "rm = []",
            "line 2 binds 'rm', an async function bound by this session (a tool or helper).",
            "Rename it (for example 'rm_').",
        ),
        (
            "import glob",
            "line 2 imports glob, but glob is the file-search tool (await glob(pattern=...));",
            "for local patterns use Path(dir).glob(...) or .rglob(...). Remove the import.",
        ),
    ] {
        let m = run(ccx.clone(), &format!("print('ran')\n{code}"), false).await;
        let python = &m.extra["python"];
        assert_eq!(m.tool_failed, Some(true), "{code}: {python}");
        assert_eq!(python["status"], "failed", "{code}: {python}");
        assert_eq!(python["error"]["type"], "SyntaxError", "{code}: {python}");
        assert_eq!(python["error"]["line"], 2, "{code}: {python}");
        let message = python["error"]["message"].as_str().unwrap();
        assert!(message.starts_with(diagnostic), "{code}: {message}");
        assert!(
            message.ends_with(&format!("{recovery} Nothing in this script ran.")),
            "{code}: {message}"
        );
        assert_eq!(python["stdout_preview"], "", "{code}: {python}");
        assert_eq!(python["stdout_bytes"], 0, "{code}: {python}");
    }

    let m = run(ccx, "kept + 1", false).await;
    assert_eq!(m.tool_failed, Some(false), "{m:?}");
    assert_eq!(saved_result(&m.extra["python"]), json!(42));
    assert_eq!(m.extra["python"]["state"]["restored"], false);
    assert!(m.extra["python"]["state"]["reset_reason"].is_null());
}

#[tokio::test]
async fn audited_scenario_interpreter_hints_and_stringio_round_trip() {
    let (dir, _app, ccx) = fixture().await;
    let original = "café\nsecond line\n";
    std::fs::write(dir.path().join("project/labels.txt"), original).unwrap();
    for (code, exception, diagnostic, hint) in [
        (
            "next(item for item in ['pear'])",
            "TypeError",
            "'list' object is not an iterator",
            "Generator expressions and map/filter/zip/enumerate/reversed return lists here: use next(iter(...), None) or index the list.",
        ),
        (
            "re.subn('a', 'b', 'aaa')",
            "AttributeError",
            "module 're' has no attribute 'subn'",
            "Use new = re.sub(p, r, s) and n = len(re.findall(p, s)).",
        ),
        (
            "Path('labels.txt').read_text(encoding='utf-8')",
            "TypeError",
            "read_text() takes no",
            "Files are always UTF-8 here: call p.read_text() or p.write_text(s) without encoding or errors; for undecodable data use p.read_bytes().decode('utf-8', errors='replace').",
        ),
    ] {
        let m = run(ccx.clone(), code, false).await;
        let error = &m.extra["python"]["error"];
        assert_eq!(m.tool_failed, Some(true), "{code}: {error}");
        assert_eq!(error["type"], exception, "{code}: {error}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(diagnostic), "{code}: {message}");
        assert_eq!(error["hint"], hint, "{code}: {error}");
        let text = m.content.content_text_only();
        assert!(text.starts_with(&format!("Error: {exception}: {message}\nHint: {hint}\n")), "{code}: {text}");
    }

    let m = run(
        ccx,
        "import io\nbuf = io.StringIO()\nbuf.write(Path('labels.txt').read_text())\nbuf.seek(0)\nbuf.read()",
        false,
    )
    .await;
    assert_eq!(m.tool_failed, Some(false), "{m:?}");
    assert_eq!(saved_result(&m.extra["python"]), json!(original));
}

#[tokio::test]
async fn grep_leaves_out_ignored_and_blocked_files() {
    let (dir, app, ccx) = fixture().await;
    let project = dir.path().join("project/src");
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    std::fs::write(
        dir.path().join("config/indexing.yaml"),
        "blocklist:\n  - ignored\nadditional_indexing_dirs: []\n",
    )
    .unwrap();
    crate::files_blocklist::reload_indexing_everywhere_now(app.gcx.clone()).await;
    std::fs::create_dir_all(project.join("ignored")).unwrap();
    std::fs::write(project.join("ignored/hidden.txt"), "needle ignored\n").unwrap();
    std::fs::write(project.join("blocked.txt"), "needle blocked\n").unwrap();
    std::fs::write(project.join("derived.txt"), "needle derived\n").unwrap();
    let mut policy = (*app.gcx.privacy_policy_load.read().unwrap().policy).clone();
    policy.blocked = vec![project.join("blocked.txt").to_string_lossy().into_owned()];
    crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
        .await
        .unwrap();
    let m = run(ccx, "grep('needle', 'src', data=True)", false).await;
    let python = &m.extra["python"];
    assert_eq!(python["status"], "completed", "{python}");
    let out = saved_result(python);
    let matched: Vec<_> = out["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["text"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(matched, ["needle derived"], "{out}");
    assert!(out["files_skipped"].as_u64().unwrap() >= 1, "{out}");
    let text = m.content.content_text_only();
    assert!(
        !text.contains("needle blocked") && !text.contains("needle ignored"),
        "{text}"
    );
}

#[tokio::test]
async fn grep_discards_results_when_the_admission_snapshot_changes() {
    let (dir, app, ccx) = fixture().await;
    let root = crate::files_correction::get_active_project_path(app.gcx.clone())
        .await
        .unwrap();
    std::fs::write(dir.path().join("project/fixture.txt"), "apple sample\n").unwrap();
    let pause = crate::python_tool::workspace::arm_pause(&root, "grep_scanned");
    let (message, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(
            run(ccx, "print(grep('apple', 'fixture.txt', data=True))", false),
            async {
                pause.reached().await;
                let blocked = vec!["fixture.txt".into()];
                crate::privacy::save_privacy_policy(
                    app.gcx.clone(),
                    refact_privacy::PrivacyPolicy {
                        blocked: blocked.clone(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                let load = app.gcx.privacy_policy_load.read().unwrap();
                assert!(load.error.is_none(), "{:?}", load.error);
                assert_eq!(load.policy.blocked, blocked);
                pause.release();
            }
        )
    })
    .await
    .unwrap();
    // The newly denied match is dropped under the current rules instead of failing the call.
    let python = &message.extra["python"];
    assert_eq!(message.tool_failed, Some(false), "{python}");
    assert_eq!(python["status"], "completed", "{python}");
    let text = message.content.content_text_only();
    assert!(!text.contains("apple sample"), "{text}");
    assert!(text.contains("matches"), "{text}");
    assert_eq!(python["files_read"], json!([]), "{python}");
    assert!(
        !message.extra.contains_key("privacy"),
        "{:?}",
        message.extra
    );
}

#[tokio::test]
async fn grep_refilters_matches_under_the_current_rules_after_a_policy_change() {
    let (dir, app, ccx) = fixture().await;
    let root = crate::files_correction::get_active_project_path(app.gcx.clone())
        .await
        .unwrap();
    std::fs::create_dir_all(dir.path().join("project/src")).unwrap();
    std::fs::write(dir.path().join("project/src/kept.txt"), "apple kept\n").unwrap();
    std::fs::write(dir.path().join("project/src/denied.txt"), "apple denied\n").unwrap();
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        refact_privacy::PrivacyPolicy {
            blocked: vec!["unrelated.txt".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let pause = crate::python_tool::workspace::arm_pause(&root, "grep_scanned");
    let (message, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(
            run(ccx, "print(grep('apple', 'src', data=True))", false),
            async {
                pause.reached().await;
                crate::privacy::save_privacy_policy(
                    app.gcx.clone(),
                    refact_privacy::PrivacyPolicy {
                        blocked: vec!["denied.txt".into()],
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                pause.release();
            }
        )
    })
    .await
    .unwrap();
    let python = &message.extra["python"];
    assert_eq!(message.tool_failed, Some(false), "{python}");
    let text = message.content.content_text_only();
    // The denied file sorts first. Never disclose whether it displaced a later preview;
    // the aggregate and audit still cover the allowed file.
    assert!(
        text.contains("'matches': []") && text.contains("'total': 1"),
        "{text}"
    );
    assert!(
        text.contains("withheld") && !text.contains("apple denied"),
        "{text}"
    );
    let read = python["files_read"].to_string();
    assert!(
        read.contains("kept.txt") && !read.contains("denied.txt"),
        "{python}"
    );
}

#[tokio::test]
async fn grep_survives_workspace_changes_when_filename_rules_are_disabled() {
    let (dir, app, ccx) = fixture().await;
    let root = crate::files_correction::get_active_project_path(app.gcx.clone())
        .await
        .unwrap();
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        refact_privacy::PrivacyPolicy {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    std::fs::write(dir.path().join("project/fixture.txt"), "apple sample\n").unwrap();
    let pause = crate::python_tool::workspace::arm_pause(&root, "grep_scanned");
    let (message, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(
            run(ccx, "print(grep('apple', 'fixture.txt', data=True))", false),
            async {
                pause.reached().await;
                let another_root = dir.path().join("another-root");
                std::fs::create_dir(&another_root).unwrap();
                assert!(crate::privacy::change_workspace_roots(&app.gcx, |roots| {
                    roots.push(another_root.clone());
                    true
                })
                .await
                .unwrap());
                assert!(!crate::privacy::filename_filter::is_enabled(&app.gcx));
                pause.release();
            },
        )
    })
    .await
    .unwrap();
    let python = &message.extra["python"];
    assert_eq!(message.tool_failed, Some(false), "{python}");
    assert_eq!(python["status"], "completed", "{python}");
    assert!(
        message.content.content_text_only().contains("apple sample"),
        "{python}"
    );
}

#[tokio::test]
async fn grep_blocks_project_relative_paths_before_reading() {
    let (dir, app, ccx) = fixture().await;
    let src = dir.path().join("project/src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("blocked.txt"), "fruit plum\n").unwrap();
    std::fs::write(src.join("allowed.txt"), "fruit pear\n").unwrap();
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        refact_privacy::PrivacyPolicy {
            blocked: vec!["src/blocked*.txt".into()],
            zones: vec![refact_privacy::Zone {
                name: "allowed-fixture".into(),
                patterns: vec!["src/allowed.txt".into()],
                send_to: vec!["model".into()],
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let explicit = run(
        ccx.clone(),
        "[grep('fruit', 'src/blocked.txt', data=True), grep('fruit', 'src/blocked.txt')]",
        false,
    )
    .await;
    let python = &explicit.extra["python"];
    assert_eq!(explicit.tool_failed, Some(false), "{python}");
    assert_eq!(
        saved_result(python),
        json!([
            {"matches": [], "total": 0, "truncated": false, "files_searched": 0, "files_skipped": 1},
            "no matches (searched 0 files)\nskipped: 1 privacy-blocked file"
        ])
    );
    assert_eq!(python["files_read"], json!([]), "{python}");
    assert!(
        !explicit.extra.contains_key("privacy"),
        "{:?}",
        explicit.extra
    );

    let directory = run(ccx, "grep('fruit', 'src', data=True)", false).await;
    let python = &directory.extra["python"];
    assert_eq!(directory.tool_failed, Some(false), "{python}");
    assert_eq!(
        saved_result(python),
        json!({
            "matches": [{"path": "src/allowed.txt", "line": 1, "text": "fruit pear"}],
            "total": 1, "truncated": false, "files_searched": 1, "files_skipped": 1
        })
    );
    let reads = python["files_read"].as_array().unwrap();
    assert_eq!(reads.len(), 1, "{reads:?}");
    let read = reads[0].as_str().unwrap();
    assert!(
        std::path::Path::new(read).ends_with("src/allowed.txt"),
        "{reads:?}"
    );
}

#[tokio::test]
async fn the_grep_listing_walks_only_the_requested_folder_and_globs_before_the_privacy_partition() {
    let (dir, app, _) = fixture().await;
    let src = dir.path().join("project/src");
    let extra = dir.path().join("extra");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&extra).unwrap();
    for name in ["a.rs", "b.rs", "secret.env"] {
        std::fs::write(src.join(name), "x").unwrap();
    }
    for n in 0..5 {
        std::fs::write(extra.join(format!("{n}.rs")), "x").unwrap();
    }
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    std::fs::write(
        dir.path().join("config/indexing.yaml"),
        format!(
            "blocklist: []\nadditional_indexing_dirs:\n  - {}\n",
            extra.display()
        ),
    )
    .unwrap();
    crate::files_blocklist::reload_indexing_everywhere_now(app.gcx.clone()).await;
    let mut policy = (*app.gcx.privacy_policy_load.read().unwrap().policy).clone();
    policy.blocked = vec![src.join("secret.env").to_string_lossy().into_owned()];
    crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
        .await
        .unwrap();
    let abort = std::sync::atomic::AtomicBool::new(false);
    let privacy = crate::privacy::filename_filter::committed(&app.gcx).unwrap();
    let snapshot = super::python_filename_filter(&privacy, "model", None, None).unwrap();
    let filter = refact_python_kernel::hostfs::FilenameFilter::new(&snapshot).unwrap();
    let request = |glob: Option<&str>| json!([{"path": src, "max_entries": 4, "glob": glob}]);
    let all = super::grep_files(app.gcx.clone(), &request(None), &abort, Some(&filter))
        .await
        .unwrap();
    assert_eq!(
        (
            all["files"].as_array().unwrap().len(),
            &all["blocked"],
            &all["truncated"]
        ),
        (2, &json!(1), &json!(false)),
        "{all}"
    );
    let rust = super::grep_files(
        app.gcx.clone(),
        &request(Some("*.rs")),
        &abort,
        Some(&filter),
    )
    .await
    .unwrap();
    assert_eq!(
        (rust["files"].as_array().unwrap().len(), &rust["blocked"]),
        (2, &json!(0)),
        "{rust}"
    );
}

// APFS (macOS) refuses a file name that is not UTF-8 (EILSEQ): there no such name can be listed.
#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn the_grep_listing_leaves_out_and_counts_names_that_are_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let (dir, app, _) = fixture().await;
    let src = dir.path().join("project/src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt")), "x").unwrap();
    std::fs::write(src.join("plain.txt"), "x").unwrap();
    let abort = std::sync::atomic::AtomicBool::new(false);
    let list = super::grep_files(
        app.gcx.clone(),
        &json!([{"path": src, "max_entries": 100}]),
        &abort,
        None,
    )
    .await
    .unwrap();
    assert_eq!(list["unlisted"], 1, "{list}");
    assert_eq!(list["files"].as_array().unwrap().len(), 1, "{list}");
}

#[tokio::test]
async fn the_grep_listing_returns_at_most_twenty_thousand_files_whatever_is_asked() {
    let (dir, app, _) = fixture().await;
    let many = dir.path().join("project/many");
    std::fs::create_dir_all(&many).unwrap();
    for n in 0..20_001 {
        std::fs::File::create(many.join(n.to_string())).unwrap();
    }
    let abort = std::sync::atomic::AtomicBool::new(false);
    let list = super::grep_files(
        app.gcx.clone(),
        &json!([{"path": many, "max_entries": 1_000_000}]),
        &abort,
        None,
    )
    .await
    .unwrap();
    assert_eq!(list["files"].as_array().unwrap().len(), 20_000);
    assert_eq!(list["truncated"], true);
}

#[cfg(unix)]
#[tokio::test]
async fn python_worktree_guard_accepts_both_spellings_of_a_symlinked_cache() {
    let dir = tempfile::tempdir().unwrap();
    let physical = dunce::canonicalize(dir.path())
        .unwrap()
        .join("physical-cache");
    let lexical = dir.path().join("linked-cache");
    std::fs::create_dir(&physical).unwrap();
    std::os::unix::fs::symlink(&physical, &lexical).unwrap();
    let source = dir.path().join("source");
    std::fs::create_dir(&source).unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&source)
            .status()
            .unwrap()
            .success());
    }
    let (_dir, app, ccx) = fixture_in(dir, lexical.clone(), None).await;
    crate::privacy::initialize_privacy(app.gcx.clone())
        .await
        .unwrap();
    let source = dunce::canonicalize(&source).unwrap();
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        refact_privacy::PrivacyPolicy {
            blocked: vec![source.join("secret.txt").to_string_lossy().into_owned()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let service =
        refact_worktrees::service::WorktreeService::new_async(lexical.clone(), source.clone())
            .await
            .unwrap();
    let checkout = service
        .create_worktree(refact_worktrees::types::CreateWorktreeRequest {
            kind: Some("chat".into()),
            ..Default::default()
        })
        .await
        .unwrap()
        .worktree
        .meta
        .root;
    std::fs::write(checkout.join("ordinary.txt"), "ordinary checkout text").unwrap();
    std::fs::write(checkout.join("secret.txt"), "secret checkout text").unwrap();
    let through_link = lexical.join(checkout.strip_prefix(&physical).unwrap());
    let unmapped = checkout.parent().unwrap().join("unmapped-checkout");
    std::fs::create_dir(&unmapped).unwrap();
    std::fs::write(unmapped.join("ordinary.txt"), "unmapped checkout text").unwrap();
    let read = |path: std::path::PathBuf| {
        let ccx = ccx.clone();
        async move {
            let code = format!("print(read({:?}))", path.to_string_lossy());
            run(ccx, &code, false).await.content.content_text_only()
        }
    };
    let ordinary = read(through_link.join("ordinary.txt")).await;
    assert!(ordinary.contains("ordinary checkout text"), "{ordinary}");
    let secret = read(through_link.join("secret.txt")).await;
    assert!(!secret.contains("secret checkout text"), "{secret}");
    let unverified = read(unmapped.join("ordinary.txt")).await;
    assert!(
        !unverified.contains("unmapped checkout text"),
        "{unverified}"
    );
}

#[tokio::test]
async fn grep_counts_do_not_reveal_whether_a_revoked_file_matched() {
    let mut counts = Vec::new();
    for revoked in ["apple revoked\n", "pear revoked\n"] {
        let (dir, app, ccx) = fixture().await;
        let root = crate::files_correction::get_active_project_path(app.gcx.clone())
            .await
            .unwrap();
        std::fs::create_dir_all(dir.path().join("project/src")).unwrap();
        std::fs::write(dir.path().join("project/src/kept.txt"), "apple kept\n").unwrap();
        std::fs::write(dir.path().join("project/src/revoked.txt"), revoked).unwrap();
        let blocked = |name: &str| refact_privacy::PrivacyPolicy {
            blocked: vec![name.into()],
            ..Default::default()
        };
        crate::privacy::save_privacy_policy(app.gcx.clone(), blocked("unrelated.txt"))
            .await
            .unwrap();
        let pause = crate::python_tool::workspace::arm_pause(&root, "grep_scanned");
        let code = "r = grep('apple', 'src', data=True)\n\
            print('counts', r['files_searched'], r['files_skipped'], r['total'], len(r['matches']))";
        let (message, ()) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::join!(run(ccx, code, false), async {
                pause.reached().await;
                crate::privacy::save_privacy_policy(app.gcx.clone(), blocked("revoked.txt"))
                    .await
                    .unwrap();
                pause.release();
            })
        })
        .await
        .unwrap();
        let text = message.content.content_text_only();
        assert!(!text.contains("apple revoked"), "{text}");
        let line = text
            .lines()
            .find(|line| line.contains("counts"))
            .map(str::to_owned);
        counts.push(line.unwrap_or_else(|| panic!("no counts in {text}")));
    }
    assert_eq!(
        counts[0], counts[1],
        "the counts reveal whether the revoked file matched"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn python_worktree_guard_resolves_a_symlinked_worktrees_directory() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let physical = dunce::canonicalize(dir.path())
        .unwrap()
        .join("physical-worktrees");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::create_dir(&physical).unwrap();
    std::os::unix::fs::symlink(&physical, cache.join("worktrees")).unwrap();
    let unmapped = physical.join("0123456789abcdef/unmapped-checkout");
    std::fs::create_dir_all(&unmapped).unwrap();
    std::fs::write(unmapped.join("ordinary.txt"), "unmapped worktrees text").unwrap();
    let (_dir, _app, ccx) = fixture_in(dir, cache, None).await;
    let code = format!(
        "print(read({:?}))",
        unmapped.join("ordinary.txt").to_string_lossy()
    );
    let text = run(ccx, &code, false).await.content.content_text_only();
    assert!(!text.contains("unmapped worktrees text"), "{text}");
}

/// A checkout admitted before its mapping, the mapping published by a registry read, then the
/// source rules committed by a refresh: Python and the provider audit agree at every step.
#[tokio::test]
async fn a_published_mapping_alone_never_authorizes_a_checkout_read() {
    for nested in [false, true] {
        let (dir, app, ccx) = fixture().await;
        let gcx = app.gcx.clone();
        let source = dir.path().join("source");
        std::fs::create_dir_all(source.join(".refact")).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(&source)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(
            source.join(".refact/privacy.yaml"),
            "blocked: [secret.txt]\n",
        )
        .unwrap();
        let service =
            refact_worktrees::service::WorktreeService::new_async(gcx.cache_dir.clone(), source)
                .await
                .unwrap();
        let checkout = service
            .create_worktree(refact_worktrees::types::CreateWorktreeRequest {
                kind: Some("chat".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .worktree
            .meta
            .root;
        std::fs::write(checkout.join("ordinary.txt"), "ordinary checkout text").unwrap();
        std::fs::write(checkout.join("secret.txt"), "secret checkout text").unwrap();
        let index = checkout.parent().unwrap().join("index.json");
        let hidden = index.with_extension("hidden");
        std::fs::rename(&index, &hidden).unwrap();
        crate::privacy::save_privacy_policy(
            gcx.clone(),
            refact_privacy::PrivacyPolicy {
                blocked: vec!["unrelated.txt".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        crate::privacy::initialize_privacy(gcx.clone())
            .await
            .unwrap();
        let admitted = if nested {
            checkout.parent().unwrap().to_path_buf()
        } else {
            checkout.clone()
        };
        assert!(crate::privacy::change_workspace_roots(&gcx, |roots| {
            roots.push(admitted.clone());
            true
        })
        .await
        .unwrap());
        std::fs::rename(&hidden, &index).unwrap();
        service.load_registry().await.unwrap();
        let destination = crate::privacy::records::provider_destination("model");
        let audit = |name: &str| {
            let path = checkout.join(name);
            crate::privacy::filename_filter::check_paths(&gcx, &destination, [path.as_path()])
        };
        let read = |name: &str| {
            let (ccx, path) = (ccx.clone(), checkout.join(name));
            async move {
                let code = format!("print(read({:?}))", path.to_string_lossy());
                run(ccx, &code, false).await.content.content_text_only()
            }
        };
        // Mapped, but the source rules are not committed yet.
        for name in ["ordinary.txt", "secret.txt"] {
            assert!(
                audit(name).is_err(),
                "nested={nested}: {name} allowed before its rules"
            );
            let text = read(name).await;
            assert!(!text.contains("checkout text"), "nested={nested}: {text}");
        }
        crate::privacy::reload_privacy(gcx.clone()).await.unwrap();
        audit("ordinary.txt").unwrap();
        assert!(matches!(
            audit("secret.txt"),
            Err(crate::privacy::filename_filter::PathCheckError::Denied(_))
        ));
        assert!(
            read("ordinary.txt")
                .await
                .contains("ordinary checkout text"),
            "nested={nested}"
        );
        assert!(
            !read("secret.txt").await.contains("secret checkout text"),
            "nested={nested}"
        );
    }
}

/// The kernel filter for `model` built the way a Python run builds it.
fn kernel_filter(
    gcx: &crate::global_context::GlobalContext,
) -> refact_python_kernel::hostfs::FilenameFilter {
    let privacy = crate::privacy::filename_filter::committed(gcx).unwrap();
    let managed = [gcx.cache_dir.join("worktrees")];
    let snapshot = python_filename_filter(&privacy, "model", None, Some(&managed[..])).unwrap();
    refact_python_kernel::hostfs::FilenameFilter::new(&snapshot).unwrap()
}

#[tokio::test]
async fn python_evaluates_each_refusal_with_its_own_exceptions() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    crate::privacy::save_privacy_policy(
        gcx.clone(),
        refact_privacy::PrivacyPolicy {
            blocked: vec!["unrelated.txt".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let source = gcx.cache_dir.join("source");
    let parent = gcx.cache_dir.join("worktrees/0123456789abcdef");
    let checkout = parent.join("checkout-id");
    let sub = checkout.join("sub");
    std::fs::create_dir_all(sub.join("deeper")).unwrap();
    std::fs::create_dir_all(source.join("sub")).unwrap();
    let mapping = crate::files_correction::RegisteredWorktreePathMapping {
        root: checkout.clone(),
        source_root: source.clone(),
        copy_of: source.clone(),
        adopted: false,
    };
    // The checkout's source rules are committed; its subroot's own project rules are not.
    crate::privacy::publish_test_scope(
        &gcx,
        vec![parent.clone(), sub.clone()],
        vec![mapping],
        vec![source.join(".refact/privacy.yaml")],
    );
    let destination = crate::privacy::records::provider_destination("model");
    let audit = |path: &std::path::Path| {
        crate::privacy::filename_filter::check_paths(&gcx, &destination, [path])
    };
    let python = kernel_filter(&gcx);
    let lifted = checkout.join("notes.txt");
    let refused = sub.join("deeper/notes.txt");
    std::fs::write(&lifted, "ordinary fixture").unwrap();
    std::fs::write(&refused, "ordinary fixture").unwrap();
    audit(&lifted).expect("the parent's exception lifts it for the provider");
    assert!(
        python.allows(&lifted),
        "the parent's exception lifts it for Python"
    );
    assert!(
        audit(&refused).is_err(),
        "the subroot's own refusal holds for the provider"
    );
    assert!(
        !python.allows(&refused),
        "another refusal's exception must not lift it in Python"
    );
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn python_checks_the_resolved_source_alias_of_a_checkout_path() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let broken = gcx.cache_dir.join("broken-project");
    std::fs::create_dir_all(broken.join(".refact")).unwrap();
    std::fs::create_dir_all(broken.join("data")).unwrap();
    std::fs::write(broken.join("data/notes.txt"), "in a refused project").unwrap();
    std::fs::write(broken.join(".refact/privacy.yaml"), "privacy_rules: [").unwrap();
    assert!(crate::privacy::change_workspace_roots(&gcx, |roots| {
        roots.push(broken.clone());
        true
    })
    .await
    .unwrap());
    let source = gcx.cache_dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    directory_alias(&broken.join("data"), &source.join("link"));
    let checkout = gcx.cache_dir.join("worktrees/0123456789abcdef/checkout-id");
    std::fs::create_dir_all(&checkout).unwrap();
    crate::privacy::publish_test_scope(
        &gcx,
        vec![broken.clone()],
        vec![crate::files_correction::RegisteredWorktreePathMapping {
            root: checkout.clone(),
            source_root: source.clone(),
            copy_of: source.clone(),
            adopted: false,
        }],
        vec![
            broken.join(".refact/privacy.yaml"),
            source.join(".refact/privacy.yaml"),
        ],
    );
    std::fs::create_dir_all(checkout.join("link")).unwrap();
    std::fs::write(checkout.join("link/notes.txt"), "ordinary").unwrap();
    let path = checkout.join("link/notes.txt");
    let destination = crate::privacy::records::provider_destination("model");
    let audit =
        |p: &std::path::Path| crate::privacy::filename_filter::check_paths(&gcx, &destination, [p]);
    assert!(matches!(
        audit(&path),
        Err(crate::privacy::filename_filter::PathCheckError::Refused(_))
    ));
    let python = kernel_filter(&gcx);
    assert!(
        !python.allows(&path),
        "its resolved source alias is in a refused project"
    );
    #[cfg(windows)]
    {
        // std::fs returns a verbatim drive (or UNC) path; registry mappings use the
        // engine's canonical spelling. The raw input must reach the same refusal.
        let verbatim = std::fs::canonicalize(&path).unwrap();
        assert!(matches!(
            audit(&verbatim),
            Err(crate::privacy::filename_filter::PathCheckError::Refused(_))
        ));
        assert!(!python.allows(&verbatim));
    }
    let normal = checkout.join("ordinary.txt");
    std::fs::write(&normal, "ordinary").unwrap();
    audit(&normal).unwrap();
    assert!(python.allows(&normal));
}

// Temporary directory aliases only. Both directory junctions (Windows) and directory
// symlinks (Unix) change canonical provenance without requiring symlinks on Windows CI.
// cmd's built-ins read a `/` anywhere in an argument as a switch, so the junction paths
// are rebuilt from their components to spell them with `\` only.
#[cfg(any(unix, windows))]
fn directory_alias(target: &std::path::Path, link: &std::path::Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link.components().collect::<std::path::PathBuf>())
        .arg(target.components().collect::<std::path::PathBuf>())
        .status()
        .unwrap()
        .success());
}

/// Refact's worktree is a copy of the whole repository, but rules name files by their place in the
/// project.
#[tokio::test]
async fn rules_of_a_project_in_a_subfolder_hold_for_every_reader_of_its_worktree() {
    use crate::files_in_workspace as files;
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let cache = crate::files_correction::canonicalize_normalized_path(gcx.cache_dir.clone());
    let repository = cache.join("repo");
    let project = repository.join("apps/shop");
    let tree = cache.join("worktrees/1111111111111111/own");
    let policy = refact_privacy::PrivacyPolicy {
        blocked: vec![
            "private/**".into(),
            repository.join("secrets/**").to_string_lossy().into(),
        ],
        ..Default::default()
    };
    crate::privacy::save_privacy_policy(gcx.clone(), policy)
        .await
        .unwrap();
    let cases = [
        ("apps/shop/notes.txt", true),
        ("apps/shop/private/key.txt", false),
        ("libs/notes.txt", true),
        ("secrets/key.txt", false),
    ];
    for path in [&repository, &tree]
        .iter()
        .flat_map(|top| cases.map(|(file, _)| top.join(file)))
    {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "fixture").unwrap();
    }
    crate::privacy::publish_test_scope(
        &gcx,
        vec![project.clone()],
        vec![crate::files_correction::RegisteredWorktreePathMapping {
            root: tree.clone(),
            source_root: project.clone(),
            copy_of: repository.clone(),
            adopted: false,
        }],
        vec![project.join(".refact/privacy.yaml")],
    );
    let worktree = crate::worktrees::types::WorktreeMeta {
        id: "own".into(),
        kind: "chat".into(),
        root: tree.clone(),
        source_workspace_root: project,
        repo_root: repository,
        branch: None,
        base_branch: None,
        base_commit: None,
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    let scope = refact_worktrees::scope::ExecutionScope::from_worktree(&worktree);
    let model = files::prepare_model_file_read_context(gcx.clone(), "model".into()).await;
    let privacy = crate::privacy::filename_filter::committed(&gcx).unwrap();
    let mut spec = python_filename_filter(&privacy, "model", Some(&scope), None).unwrap();
    let kernel = refact_python_kernel::hostfs::FilenameFilter::new(&spec).unwrap();
    // The chat's own worktree is known without its registration, too.
    spec.aliases.clear();
    let unregistered = refact_python_kernel::hostfs::FilenameFilter::new(&spec).unwrap();
    let destination = crate::privacy::records::provider_destination("model");
    for (file, allowed) in cases {
        let path = tree.join(file);
        let read = files::get_file_text_from_memory_or_disk_for_model_context_with_context(
            gcx.clone(),
            &path,
            &model,
            None,
        )
        .await;
        let sent = crate::privacy::filename_filter::check_paths(&gcx, &destination, [&*path]);
        for (reader, ok) in [
            ("read", read.is_ok()),
            ("provider", sent.is_ok()),
            ("kernel", kernel.allows(&path)),
            ("kernel, unregistered", unregistered.allows(&path)),
        ] {
            assert_eq!(ok, allowed, "{reader}: {file}");
        }
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn canonical_input_alias_cannot_lend_another_targets_exception() {
    use crate::files_correction::RegisteredWorktreePathMapping as Mapping;
    use crate::privacy::filename_filter::{check_paths, PathCheckError};

    let gcx = crate::global_context::tests::make_test_gcx().await;
    crate::privacy::save_privacy_policy(
        gcx.clone(),
        refact_privacy::PrivacyPolicy {
            blocked: vec!["unrelated.txt".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let cache = crate::files_correction::canonicalize_normalized_path(gcx.cache_dir.clone());
    let checkout = cache.join("worktrees/1111111111111111/checkout");
    let source = cache.join("source-one");
    let parent = cache.join("worktrees/2222222222222222");
    let verified = parent.join("verified");
    let unverified = parent.join("unverified");
    let other_source = cache.join("source-two");
    for dir in [&checkout, &source, &verified, &unverified, &other_source] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for dir in [&verified, &unverified] {
        std::fs::write(dir.join("notes.txt"), "test").unwrap();
    }
    directory_alias(&unverified, &checkout.join("linked"));
    directory_alias(&verified, &source.join("linked"));
    directory_alias(&verified, &parent.join("valid-link"));
    crate::privacy::publish_test_scope(
        &gcx,
        vec![parent.clone()],
        vec![
            Mapping {
                root: checkout.clone(),
                source_root: source.clone(),
                copy_of: source.clone(),
                adopted: false,
            },
            Mapping {
                root: verified.clone(),
                source_root: other_source.clone(),
                copy_of: other_source.clone(),
                adopted: false,
            },
        ],
        vec![
            source.join(".refact/privacy.yaml"),
            other_source.join(".refact/privacy.yaml"),
        ],
    );
    let destination = crate::privacy::records::provider_destination("model");
    let python = kernel_filter(&gcx);
    let valid = parent.join("valid-link/notes.txt");
    check_paths(&gcx, &destination, [valid.as_path()]).expect("verified target");
    assert!(
        python.allows(&valid),
        "the actual verified target keeps its exception"
    );
    let different_target = checkout.join("linked/notes.txt");
    assert!(matches!(
        check_paths(&gcx, &destination, [different_target.as_path()]),
        Err(PathCheckError::Refused(_))
    ));
    assert!(
        !python.allows(&different_target),
        "an unrelated source alias cannot lift a refusal"
    );
    // Check the refusal itself, not just the separate managed-worktree read guard.
    let privacy = crate::privacy::filename_filter::committed(&gcx).unwrap();
    let snapshot = python_filename_filter(&privacy, "model", None, None).unwrap();
    let without_guard = refact_python_kernel::hostfs::FilenameFilter::new(&snapshot).unwrap();
    assert!(without_guard.allows(&valid));
    assert!(!without_guard.allows(&different_target));
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn scoped_read_target_ownership_agrees_across_consumers() {
    use crate::files_correction::RegisteredWorktreePathMapping;
    use crate::files_in_workspace as files;
    let gcx = crate::global_context::tests::make_test_gcx().await;
    crate::privacy::save_privacy_policy(
        gcx.clone(),
        refact_privacy::PrivacyPolicy {
            blocked: vec!["configured.txt".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let cache = crate::files_correction::canonicalize_normalized_path(gcx.cache_dir.clone());
    let parent = cache.join("worktrees/1111111111111111");
    let verified = parent.join("verified");
    let refused = parent.join("unregistered");
    let source = cache.join("source");
    for dir in [&verified, &refused, &source, &verified.join("projection")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "ordinary fixture").unwrap();
    }
    std::fs::write(verified.join("configured.txt"), "configured fixture").unwrap();
    let builtin = verified.join("project_browser_profiles/test/refact-shell/notes.txt");
    std::fs::create_dir_all(builtin.parent().unwrap()).unwrap();
    std::fs::write(&builtin, "builtin fixture").unwrap();
    directory_alias(&verified, &parent.join("verified-link"));
    directory_alias(&refused, &verified.join("other"));
    std::fs::create_dir_all(source.join("other")).unwrap();
    std::fs::write(source.join("other/notes.txt"), "ordinary source fixture").unwrap();
    directory_alias(&refused, &source.join("projection"));
    crate::privacy::publish_test_scope(
        &gcx,
        vec![parent.clone()],
        vec![RegisteredWorktreePathMapping {
            root: verified.clone(),
            source_root: source.clone(),
            copy_of: source.clone(),
            adopted: false,
        }],
        vec![source.join(".refact/privacy.yaml")],
    );
    let editor = files::prepare_file_read_context(gcx.clone()).await;
    let model = files::prepare_model_file_read_context(gcx.clone(), "model".into()).await;
    let privacy = crate::privacy::filename_filter::committed(&gcx).unwrap();
    let spec = python_filename_filter(&privacy, "model", None, None).unwrap();
    let kernel = refact_python_kernel::hostfs::FilenameFilter::new(&spec).unwrap();
    let destination = crate::privacy::records::provider_destination("model");
    let mut differences = Vec::new();
    for (path, allow) in [
        (verified.join("notes.txt"), true),
        (parent.join("verified-link/notes.txt"), true),
        (source.join("notes.txt"), true),
        (source.join("other/notes.txt"), false),
        (
            std::fs::canonicalize(verified.join("notes.txt")).unwrap(),
            true,
        ),
        (verified.join("configured.txt"), false),
        (builtin, false),
        (refused.join("notes.txt"), false),
        (verified.join("other/notes.txt"), false),
        (verified.join("projection/notes.txt"), false),
        (verified.join("absent.txt"), false),
    ] {
        let prep = files::check_file_privacy_for_read_preparation_with_context(&model, &path);
        let read = files::get_file_text_from_memory_or_disk_for_model_context_with_context(
            gcx.clone(),
            &path,
            &model,
            None,
        )
        .await;
        let plain = files::get_file_text_from_memory_or_disk_with_context(
            gcx.clone(),
            &path,
            &editor,
            None,
        )
        .await;
        for (consumer, ok) in [
            ("prepare", prep.is_ok()),
            ("model read", read.is_ok()),
            ("editor read", plain.is_ok()),
            (
                "provider",
                crate::privacy::filename_filter::check_paths(&gcx, &destination, [path.as_path()])
                    .is_ok(),
            ),
            ("kernel", kernel.allows(&path)),
        ] {
            if ok != allow {
                differences.push((path.clone(), consumer, ok, allow));
            }
        }
    }
    assert!(
        differences.is_empty(),
        "(file, consumer, allowed, expected): {differences:#?}"
    );
}

#[tokio::test]
async fn a_mode_removed_after_authorization_never_yields_a_write_capable_policy() {
    let (dir, app, ccx) = fixture().await;
    let modes = dir.path().join("project/.refact/modes");
    std::fs::create_dir_all(&modes).unwrap();
    let mode_file = modes.join("fixture_writes.yaml");
    std::fs::write(
        &mode_file,
        "schema_version: 1\nid: fixture_writes\ntools: [python, create_textdoc, update_textdoc, rm, mv]\ntool_confirm:\n  rules:\n    - match: '*'\n      action: auto\n",
    )
    .unwrap();
    crate::yaml_configs::customization_registry::invalidate_all_registry_caches(app.gcx.clone())
        .await;
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&app.gcx, &root)
        .await;
    let session = app.chat.sessions.read().await["python-test"].clone();
    let thread = {
        let mut live = session.lock().await;
        live.thread.mode = "fixture_writes".into();
        live.thread.model = "model".into();
        live.thread.auto_approve_editing_tools = true;
        live.thread.clone()
    };
    let catalog = app
        .tool_registry
        .acquire_tool_catalog("fixture_writes", Some("model"), None)
        .await;
    let authorized = super::script_writes(&app, &ccx, &catalog, &[], &thread).await;
    assert!(
        authorized.update,
        "the fixture must authorize writes while its mode exists"
    );

    std::fs::remove_file(&mode_file).unwrap();
    crate::yaml_configs::customization_registry::invalidate_all_registry_caches(app.gcx.clone())
        .await;
    // The committed view reloads in the background; let that reload publish the removal.
    let _ = super::script_writes(&app, &ccx, &catalog, &[], &thread).await;
    app.gcx.committed_registries.settle().await;
    let policy = super::script_writes(&app, &ccx, &catalog, &[], &thread).await;
    assert!(
        !(policy.create || policy.update || policy.delete || policy.rename),
        "a removed mode's empty rules authorized script writes"
    );
}
