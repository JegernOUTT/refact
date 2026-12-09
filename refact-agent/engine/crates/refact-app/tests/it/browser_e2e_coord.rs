use super::*;

use std::time::Instant;

use refact_integrations_rt::integrations::browser_controller::execute_request_for_actor;
use refact_integrations_rt::integrations::browser_runtime::project_browser::open_project_tab;
use refact_lsp::refact_browser::shell::activity::AgentActor;
use refact_lsp::refact_browser::shell::events::{
    AgentAccess, AgentPhase, Cursor, Dialog, DialogClosedBy, DialogKind, Read, ShellEvent,
    ShellEvents,
};
use refact_lsp::refact_browser::shell::journal::HumanActivityKind;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn project_recovery_cannot_bootstrap_through_another_chats_active_tab() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = launch_browser(&profile);
    runtime.reattach("project-browser:scoped-pointer-recovery-test");
    let a = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let b = open_project_tab(&mut runtime, Some("chat-b")).unwrap();
    a.evaluate(
        "document.body.innerHTML = '<button onmousedown=this.remove()>Detach</button>'",
        false,
    )
    .unwrap();
    b.evaluate("document.title = 'chat B document'", false)
        .unwrap();
    let b_id = b.get_target_id().clone();
    let b_url = b.get_url();
    let b_meta = runtime.tab_meta[&b_id].clone();
    runtime.set_active_tab_target_id(&b_id);
    let generation = runtime.runtime_id.clone();
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let policy = ImagePolicy::default();
    let call = |chat: &'static str, value| {
        let runtime = runtime.clone();
        let policy = &policy;
        async move {
            let actor = agent(chat);
            let request = serde_json::from_value(value).unwrap();
            tokio::time::timeout(
                Duration::from_secs(10),
                execute_request_for_actor(runtime, request, policy, Some(&actor), true),
            )
            .await
            .expect("the batch ends within 10 s")
        }
    };
    let unknown = call(
        "chat-a",
        serde_json::json!({"page_context":"none", "continue_on_error":true, "steps":[
            {"action":"click", "locator":{"by":"css", "value":"button"}},
            {"action":"eval", "expression":"throw new Error('must not run')"}
        ]}),
    )
    .await
    .unwrap();
    assert_eq!(
        unknown.steps[0].outcome.as_deref(),
        Some("effect_unknown"),
        "{unknown:?}"
    );
    assert!(unknown.steps[1].skipped);
    assert!(!unknown.recovery.unwrap().state_lost);
    assert!(unknown.steps[0]
        .error
        .as_ref()
        .unwrap()
        .contains(a.get_target_id().as_str()));
    let peer = call("chat-b", serde_json::json!({"page_context":"none", "steps":[{"action":"eval", "expression":"document.title"}]})).await.unwrap();
    assert!(peer.ok, "{peer:?}");
    assert_eq!(peer.tab_id.as_deref(), Some(b_id.as_str()));
    assert_eq!(
        peer.steps[0].data.as_ref().unwrap()["value"],
        "chat B document"
    );

    {
        let mut rt = runtime.lock().await;
        rt.fence_after_relaunch("test connection loss");
        assert_eq!(rt.get_active_tab().unwrap().get_target_id(), &b_id);
        assert!(rt.get_tool_active_tab().is_none());
    }
    let destination = "data:text/html,<title>chat A recovery</title>";
    let refused = call("chat-a", serde_json::json!({"page_context":"none", "acknowledge_session_generation":generation, "steps":[{"action":"navigate", "url":destination}]})).await.unwrap();
    assert!(
        !refused.ok,
        "fenced unpinned navigate must not dispatch to B: {refused:?}"
    );
    assert!(refused.steps[0]
        .error
        .as_ref()
        .unwrap()
        .contains("open_tab"));
    assert_eq!(runtime.lock().await.tab_meta[&b_id], b_meta);
    assert_eq!(b.get_url(), b_url);
    let fresh = call("chat-a", serde_json::json!({"page_context":"none", "steps":[{"action":"open_tab"},{"action":"navigate", "url":destination}]})).await.unwrap();
    assert!(fresh.ok, "{fresh:?}");
    let fresh_id = fresh.tab_id.unwrap();
    assert_ne!(fresh_id, b_id);
    assert_ne!(&fresh_id, a.get_target_id());
    let rt = runtime.lock().await;
    assert_eq!(
        rt.tab_meta[&fresh_id].opened_by_chat.as_deref(),
        Some("chat-a")
    );
    assert_eq!(rt.tab_meta[&b_id], b_meta);
    assert_eq!(b.get_title().unwrap(), "chat B document");
    assert_eq!(b.get_url(), b_url);
}

fn project_runtime(profile: &TempDir, project: &str) -> BrowserRuntime {
    let mut runtime = launch_browser(profile);
    runtime.reattach(&format!("project-browser:{project}"));
    runtime
        .start_project_shell(
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            Arc::new(tokio::sync::Notify::new()),
        )
        .unwrap();
    runtime
}

fn agent(chat: &str) -> AgentActor {
    AgentActor {
        chat_id: chat.to_string(),
        root_chat_id: Some(format!("{chat}-root")),
    }
}

async fn chat_batch(
    runtime: &Arc<tokio::sync::Mutex<BrowserRuntime>>,
    chat: &str,
    request: serde_json::Value,
) -> Result<ExecutionReport, String> {
    let actor = agent(chat);
    tokio::time::timeout(
        Duration::from_secs(30),
        execute_request_for_actor(
            runtime.clone(),
            serde_json::from_value(request).unwrap(),
            &ImagePolicy::default(),
            Some(&actor),
            true,
        ),
    )
    .await
    .expect("the batch ends within 30 s")
}

async fn hub_knows(events: &ShellEvents, tab_id: &str) {
    for _ in 0..200 {
        if events.tab(tab_id).is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the shell hub never learned tab {tab_id}");
}

fn drain(events: &ShellEvents, cursor: &mut Cursor) -> Vec<ShellEvent> {
    let mut seen = Vec::new();
    while let Read::Event(envelope) = events.next(cursor) {
        seen.push((*envelope.event).clone());
    }
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_project_batch_announces_start_steps_and_end_and_mirrors_them_in_tab_state() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-activity");
    let tab = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let tab_id = tab.get_target_id().clone();
    let ownership = runtime.ownership.clone();
    let events = ownership.shell_events().unwrap().clone();
    hub_knows(&events, &tab_id).await;
    let (mut cursor, _) = events.begin(None);
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let batch = tokio::spawn({
        let runtime = runtime.clone();
        async move {
            chat_batch(&runtime, "chat-a", json!({"page_context":"none","steps":[
                {"action":"set_content","html":"<button id=go onclick=\"this.textContent='done'\">Go</button>"},
                {"action":"click","locator":{"by":"css","value":"#go"}},
                {"action":"wait_seconds","seconds":0.6},
                {"action":"get_text","locator":{"by":"css","value":"#go"}}
            ]}))
            .await
        }
    });
    let mut during = None;
    for _ in 0..200 {
        if let Some(agent) = events.tab(&tab_id).and_then(|tab| tab.agent) {
            if agent.step.is_some() {
                during = Some(agent);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let during = during.expect("TabState.agent is set while the batch runs");
    assert!(ownership.shell_journal().agent_active(&tab_id));
    let report = batch.await.unwrap().unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(report.tab_id.as_deref(), Some(tab_id.as_str()));
    assert!(!ownership.shell_journal().agent_active(&tab_id));
    let cleared = Instant::now() + Duration::from_secs(2);
    while events.tab(&tab_id).unwrap().agent.is_some() {
        assert!(
            Instant::now() < cleared,
            "TabState.agent stays set after the batch ended"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        (during.chat_id.as_str(), during.root_chat_id.as_deref()),
        ("chat-a", Some("chat-a-root"))
    );

    let activity = drain(&events, &mut cursor)
        .into_iter()
        .filter_map(|event| match event {
            ShellEvent::AgentActivity {
                tab_id,
                chat_id,
                batch_id,
                phase,
                step,
                ok,
                ..
            } => Some((tab_id, chat_id, batch_id, phase, step, ok)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        activity.iter().all(|(tab, chat, batch, ..)| {
            tab == &tab_id && chat == "chat-a" && batch == &during.batch_id
        }),
        "{activity:?}"
    );
    assert_eq!(
        activity
            .iter()
            .map(|(_, _, _, phase, step, ok)| (*phase, step.as_ref().map(|step| step.index), *ok))
            .collect::<Vec<_>>(),
        [
            (AgentPhase::Start, None, None),
            (AgentPhase::Step, Some(0), None),
            (AgentPhase::Step, Some(1), None),
            (AgentPhase::Step, Some(2), None),
            (AgentPhase::Step, Some(3), None),
            (AgentPhase::End, None, Some(true)),
        ]
    );
    let click = activity[2].4.clone().unwrap();
    assert_eq!(
        (click.action.as_str(), click.summary.as_str()),
        ("click", "click #go")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_page_step_waits_for_a_dialog_held_for_the_user_then_fails_with_dialog_pending() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-dialog");
    let tab = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let tab_id = tab.get_target_id().clone();
    let events = runtime.ownership.shell_events().unwrap().clone();
    hub_knows(&events, &tab_id).await;
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let held = |dialog_id: &str| ShellEvent::DialogOpened {
        tab_id: tab_id.clone(),
        dialog: Dialog {
            dialog_id: dialog_id.to_string(),
            kind: DialogKind::Confirm,
            message: "Discard changes? token=hunter2".to_string(),
            default_prompt: String::new(),
            frame_origin: "https://example.com".to_string(),
            during_agent: false,
            opened_ms: 1,
        },
    };
    events.publish(held("held-1"));

    let started = std::time::Instant::now();
    let refused = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","continue_on_error":true,"steps":[
            {"action":"eval","expression":"1 + 1"},
            {"action":"eval","expression":"2 + 2"}
        ]}),
    )
    .await
    .unwrap();
    let waited = started.elapsed();
    assert!(!refused.ok, "{refused:?}");
    for step in &refused.steps {
        assert_eq!(step.outcome.as_deref(), Some("dialog_pending"), "{step:?}");
    }
    let error = refused.steps[0].error.clone().unwrap();
    assert!(
        error.starts_with("dialog_pending: a confirm dialog"),
        "{error}"
    );
    assert!(!error.contains("hunter2"), "{error}");
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_millis(3500),
        "the second step must not wait for the same dialog again: {waited:?}"
    );

    let armed = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[
            {"action":"handle_dialog","accept":true,"prompt_text":"typed by the agent"}
        ]}),
    )
    .await
    .unwrap();
    assert!(armed.ok, "{armed:?}");
    assert_eq!(
        armed.steps[0].summary, "Armed acceptance for the next dialog",
        "a dialog the browser no longer shows falls back to arming the next one"
    );

    let answered = tokio::spawn({
        let events = events.clone();
        let tab_id = tab_id.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            events.publish(ShellEvent::DialogClosed {
                tab_id,
                dialog_id: "held-1".to_string(),
                by: DialogClosedBy::User,
            });
        }
    });
    let started = std::time::Instant::now();
    let proceeded = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"eval","expression":"prompt('Name?')"}]}),
    )
    .await
    .unwrap();
    answered.await.unwrap();
    assert!(proceeded.ok, "{proceeded:?}");
    assert_eq!(
        proceeded.steps[0].data.as_ref().unwrap()["value"],
        "typed by the agent",
        "the armed answer is used by the page's next dialog"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_tab_the_user_took_over_is_refused_and_listed_without_url_or_title() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-takeover");
    let own = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let private = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    own.evaluate("document.title = 'agent page'", false)
        .unwrap();
    private
        .evaluate("document.title = 'user private page'", false)
        .unwrap();
    let own_id = own.get_target_id().clone();
    let private_id = private.get_target_id().clone();
    runtime.tab_meta.get_mut(&private_id).unwrap().agent_access = AgentAccess::UserOnly;
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let takeover = format!("The user has taken over tab {private_id}");

    let explicit = chat_batch(
        &runtime,
        "chat-a",
        json!({"target":{"type":"id","id":private_id},"page_context":"none","steps":[{"action":"eval","expression":"document.title"}]}),
    )
    .await
    .unwrap_err();
    assert_eq!(explicit, takeover);

    let default = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"eval","expression":"document.title"},{"action":"list_tabs"}]}),
    )
    .await
    .unwrap();
    assert!(default.ok, "{default:?}");
    assert_eq!(default.tab_id.as_deref(), Some(own_id.as_str()));
    let tabs = default.steps[1].data.as_ref().unwrap()["tabs"]
        .as_array()
        .unwrap()
        .clone();
    let listed = |id: &str| tabs.iter().find(|tab| tab["id"] == id).unwrap().clone();
    let hidden = listed(&private_id);
    assert_eq!(
        (&hidden["url"], &hidden["title"], &hidden["agent_access"]),
        (&json!(""), &json!(""), &json!("user_only"))
    );
    assert_eq!(listed(&own_id)["title"], "agent page");
    assert!(listed(&own_id).get("agent_access").is_none());

    let switched = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"switch_tab","tab":{"type":"id","id":private_id}}]}),
    )
    .await
    .unwrap();
    assert!(!switched.ok);
    assert_eq!(switched.steps[0].error.as_deref(), Some(takeover.as_str()));

    let closed = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"close_tab","tab":{"type":"id","id":private_id}}]}),
    )
    .await
    .unwrap();
    assert!(!closed.ok);
    assert_eq!(closed.steps[0].error.as_deref(), Some(takeover.as_str()));
    assert!(
        runtime.lock().await.find_tab(&private_id).is_some(),
        "the user's tab stays open"
    );

    let targets = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[
            {"action":"cdp_send","method":"Target.getTargets","target":"browser"},
            {"action":"cdp_send","method":"Target.getTargetInfo","params":{"targetId":private_id},"target":"browser"}
        ]}),
    )
    .await
    .unwrap();
    assert!(targets.ok, "{targets:?}");
    let result =
        |index: usize| targets.steps[index].data.as_ref().unwrap()["cdp_send"]["result"].clone();
    let infos = result(0)["targetInfos"].as_array().unwrap().clone();
    let info = |id: &str| {
        infos
            .iter()
            .find(|info| info["targetId"] == id)
            .unwrap()
            .clone()
    };
    let hidden = info(&private_id);
    assert_eq!(
        (&hidden["url"], &hidden["title"], &hidden["type"]),
        (&json!(""), &json!(""), &json!("page"))
    );
    assert_eq!(info(&own_id)["title"], "agent page");
    let single = result(1)["targetInfo"].clone();
    assert_eq!(
        (&single["targetId"], &single["url"], &single["title"]),
        (&json!(private_id), &json!(""), &json!(""))
    );

    let takes_over = tokio::spawn({
        let runtime = runtime.clone();
        let own_id = own_id.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            runtime
                .lock()
                .await
                .tab_meta
                .get_mut(&own_id)
                .unwrap()
                .agent_access = AgentAccess::UserOnly;
        }
    });
    let interrupted = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"screenshot","steps":[
            {"action":"eval","expression":"1"},
            {"action":"wait_seconds","seconds":1.0},
            {"action":"eval","expression":"document.title"}
        ]}),
    )
    .await
    .unwrap();
    takes_over.await.unwrap();
    assert!(!interrupted.ok);
    assert!(interrupted.steps[1].ok);
    assert_eq!(
        interrupted.steps[2].error.as_deref(),
        Some(format!("The user has taken over tab {own_id}").as_str())
    );
    assert_eq!(
        interrupted.steps[2].outcome.as_deref(),
        Some("not_dispatched")
    );
    assert_eq!(interrupted.tab_id, None);
    assert_eq!(interrupted.url, None);
    assert!(interrupted.screenshot.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_report_lists_what_the_user_did_on_its_tab_during_the_batch() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-human");
    let tab = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let tab_id = tab.get_target_id().clone();
    let ownership = runtime.ownership.clone();
    ownership
        .shell_journal()
        .record_human(&tab_id, HumanActivityKind::Pointer);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let user = tokio::spawn({
        let ownership = ownership.clone();
        let tab = tab.clone();
        let tab_id = tab_id.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            tokio::task::spawn_blocking(move || {
                tab.navigate_to("data:text/html,<title>user moved here</title>")
                    .unwrap();
            })
            .await
            .unwrap();
            ownership
                .shell_journal()
                .record_human(&tab_id, HumanActivityKind::Navigate);
        }
    });
    let report = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"wait_seconds","seconds":1.2}]}),
    )
    .await
    .unwrap();
    user.await.unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(
        report.human_activity.len(),
        1,
        "{:?}",
        report.human_activity
    );
    let note = &report.human_activity[0];
    assert_eq!(
        (note.tab_id.as_str(), note.kind.as_str(), note.count),
        (tab_id.as_str(), "navigate", 1)
    );
    assert!(note.first_ms <= note.last_ms);

    let quiet = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"eval","expression":"1"}]}),
    )
    .await
    .unwrap();
    assert!(
        quiet.human_activity.is_empty(),
        "{:?}",
        quiet.human_activity
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn one_chats_reset_keeps_another_chats_clock_cpu_throttling_and_routes() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-reset");
    let a = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let b = open_project_tab(&mut runtime, Some("chat-b")).unwrap();
    let a_id = a.get_target_id().clone();
    let b_id = b.get_target_id().clone();
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let setup = |route: &str| {
        json!({"page_context":"none","steps":[
            {"action":"clock_install","time":1577836800000i64},
            {"action":"set_cpu_throttling","rate":4},
            {"action":"route","pattern":route,"handler":{"type":"fulfill","body":"mocked"}},
            {"action":"set_offline","offline":false}
        ]})
    };
    let a_setup = chat_batch(&runtime, "chat-a", setup("**/coord-a-route"))
        .await
        .unwrap();
    let b_setup = chat_batch(&runtime, "chat-b", setup("**/coord-b-route"))
        .await
        .unwrap();
    assert!(a_setup.ok && b_setup.ok, "{a_setup:?} {b_setup:?}");
    assert_eq!(a_setup.tab_id.as_deref(), Some(a_id.as_str()));
    assert_eq!(b_setup.tab_id.as_deref(), Some(b_id.as_str()));
    assert!(a_setup.steps[2].summary.contains("other chats use"));
    assert!(a_setup.steps[3].summary.contains("reset does not undo it"));

    let reset = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"reset"}]}),
    )
    .await
    .unwrap();
    assert!(reset.ok, "{reset:?}");
    let year = |tab: &Arc<Tab>| {
        tab.evaluate("new Date().getUTCFullYear()", false)
            .unwrap()
            .value
            .unwrap()
            .as_i64()
            .unwrap()
    };
    assert_eq!(
        year(&b),
        2020,
        "chat B's fake clock survives chat A's reset"
    );
    assert_ne!(year(&a), 2020);
    {
        let rt = runtime.lock().await;
        assert_eq!(
            rt.cpu_throttled_tabs.iter().cloned().collect::<Vec<_>>(),
            [b_id.clone()]
        );
        let routes = rt
            .route_registry
            .list()
            .into_iter()
            .map(|route| route.pattern)
            .collect::<Vec<_>>();
        assert_eq!(routes, [UrlPattern::Text("**/coord-b-route".to_string())]);
    }
    let data = &reset.steps[0].data.as_ref().unwrap()["reset"];
    assert_eq!(data["scope"], "chat");
    assert_eq!(data["tabs"], json!([a_id]));
    assert_eq!(data["routes"], 1);
    assert_eq!(data["clock_cleared"], true);
    assert_eq!(data["cpu_throttling_cleared"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn websocket_frames_and_routed_requests_are_reported_only_to_their_own_tab() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let echo = WsEchoServer::start().await.unwrap();
    let server = FixtureServer::start().await.unwrap();
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-scope");
    let a = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let b = open_project_tab(&mut runtime, Some("chat-b")).unwrap();
    for tab in [&a, &b] {
        tab.navigate_to(&server.url("nav-destination.html"))
            .unwrap()
            .wait_until_navigated()
            .unwrap();
    }
    let api = server.url("coord-private-api");
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let routed = chat_batch(
        &runtime,
        "chat-b",
        json!({"page_context":"none","steps":[{"action":"route","pattern":"**/coord-private-api","handler":{"type":"fulfill","body":"b-only"}}]}),
    )
    .await
    .unwrap();
    assert!(routed.ok, "{routed:?}");
    b.evaluate(
        &format!(
            "Promise.all([fetch({api:?}).then(response => response.text()), new Promise(done => {{ const socket = new WebSocket({:?}); socket.onopen = () => socket.send('b-private-frame'); socket.onmessage = event => done(event.data); }})])",
            echo.url()
        ),
        true,
    )
    .unwrap();
    let a_report = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"eval","expression":"1"}]}),
    )
    .await
    .unwrap();
    assert!(a_report.ok, "{a_report:?}");
    assert_eq!(a_report.tab_id.as_deref(), Some(a.get_target_id().as_str()));
    assert!(a_report.websockets.is_empty(), "{:?}", a_report.websockets);
    assert!(
        a_report.intercepted_requests.is_empty(),
        "{:?}",
        a_report.intercepted_requests
    );

    let b_report = chat_batch(
        &runtime,
        "chat-b",
        json!({"page_context":"none","steps":[{"action":"eval","expression":"1"}]}),
    )
    .await
    .unwrap();
    assert!(b_report.ok, "{b_report:?}");
    assert!(
        b_report
            .websockets
            .iter()
            .any(|event| event.data.as_deref() == Some("b-private-frame")),
        "{:?}",
        b_report.websockets
    );
    assert_eq!(
        b_report
            .intercepted_requests
            .iter()
            .map(|request| request.url.as_str())
            .collect::<Vec<_>>(),
        [api.as_str()]
    );
}

fn utc_year(tab: &Arc<Tab>) -> i64 {
    tab.evaluate("new Date().getUTCFullYear()", false)
        .unwrap()
        .value
        .unwrap()
        .as_i64()
        .unwrap()
}

fn navigate_fixture(tab: &Arc<Tab>, server: &FixtureServer, page: &str) {
    tab.navigate_to(&server.url(page))
        .unwrap()
        .wait_until_navigated()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_chat_reset_leaves_other_chats_tabs_and_taken_over_tabs_alone() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-reset-scope");
    let a_own = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let a_private = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let b_own = open_project_tab(&mut runtime, Some("chat-b")).unwrap();
    let a_own_id = a_own.get_target_id().clone();
    let a_private_id = a_private.get_target_id().clone();
    let b_own_id = b_own.get_target_id().clone();
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    for (chat, tab) in [
        ("chat-a", &a_own_id),
        ("chat-a", &a_private_id),
        ("chat-b", &b_own_id),
    ] {
        let installed = chat_batch(
            &runtime,
            chat,
            json!({"target":{"type":"id","id":tab},"page_context":"none","steps":[
                {"action":"clock_install","time":1577836800000i64}
            ]}),
        )
        .await
        .unwrap();
        assert!(installed.ok, "{installed:?}");
    }
    for tab in [&a_own, &a_private, &b_own] {
        assert_eq!(utc_year(tab), 2020);
    }
    runtime
        .lock()
        .await
        .tab_meta
        .get_mut(&a_private_id)
        .unwrap()
        .agent_access = AgentAccess::UserOnly;

    let reset = chat_batch(
        &runtime,
        "chat-a",
        json!({"target":{"type":"id","id":b_own_id},"page_context":"none","steps":[{"action":"reset"}]}),
    )
    .await
    .unwrap();
    assert!(reset.ok, "{reset:?}");
    assert_eq!(
        utc_year(&b_own),
        2020,
        "chat B's clock survives chat A's reset aimed at B's tab"
    );
    assert_eq!(
        utc_year(&a_private),
        2020,
        "a taken-over tab is not touched"
    );
    assert_ne!(utc_year(&a_own), 2020);
    assert_eq!(
        reset.steps[0].data.as_ref().unwrap()["reset"]["tabs"],
        json!([a_own_id])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_reset_by_the_only_chat_with_state_also_clears_runtime_wide_settings() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-reset-single");
    let tab = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let native = tab.evaluate("innerWidth", false).unwrap().value;
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let narrowed = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"set_viewport","width":500,"height":400}]}),
    )
    .await
    .unwrap();
    assert!(narrowed.ok, "{narrowed:?}");
    assert_eq!(
        tab.evaluate("innerWidth", false).unwrap().value,
        Some(json!(500))
    );

    let reset = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"reset"}]}),
    )
    .await
    .unwrap();
    assert!(reset.ok, "{reset:?}");
    assert!(runtime.lock().await.context_state.viewport.is_none());
    assert_eq!(tab.evaluate("innerWidth", false).unwrap().value, native);
    let data = &reset.steps[0].data.as_ref().unwrap()["reset"];
    assert_eq!(data["emulation_cleared"], true, "{data}");
    assert!(data.get("scope").is_none(), "{data}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn outside_project_browsers_a_reset_clears_everything_for_any_chat() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = launch_browser(&profile);
    runtime.reattach("coord-plain-session");
    let a = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    open_project_tab(&mut runtime, Some("chat-b")).unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let routed = chat_batch(
        &runtime,
        "chat-b",
        json!({"page_context":"none","steps":[
            {"action":"route","pattern":"**/coord-plain-b","handler":{"type":"abort","reason":"failed"}}
        ]}),
    )
    .await
    .unwrap();
    assert!(routed.ok, "{routed:?}");
    assert!(
        !routed.steps[0].summary.contains("other chats use"),
        "{}",
        routed.steps[0].summary
    );
    let offline = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"set_offline","offline":true}]}),
    )
    .await
    .unwrap();
    assert!(offline.ok, "{offline:?}");
    assert_eq!(
        a.evaluate("navigator.onLine", false).unwrap().value,
        Some(json!(false))
    );

    let reset = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"reset"}]}),
    )
    .await
    .unwrap();
    assert!(reset.ok, "{reset:?}");
    assert_eq!(
        a.evaluate("navigator.onLine", false).unwrap().value,
        Some(json!(true))
    );
    assert!(runtime.lock().await.route_registry.list().is_empty());
    assert!(reset.steps[0].data.as_ref().unwrap()["reset"]
        .get("scope")
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_chat_reset_removes_only_its_own_scripts_handlers_and_routes() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let server = FixtureServer::start().await.unwrap();
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-reset-ledger");
    open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let b = open_project_tab(&mut runtime, Some("chat-b")).unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    for (chat, name) in [("chat-a", "a"), ("chat-b", "b")] {
        let registered = chat_batch(
            &runtime,
            chat,
            json!({"page_context":"none","steps":[
                {"action":"add_init_script","content":format!("window.__{name} = 1")},
                {"action":"route_web_socket","pattern":format!("ws://**/coord-{name}-ws")},
                {"action":"add_locator_handler","name":format!("{name}-handler"),
                 "locator":{"by":"css","value":format!("#never-{name}")},"handler":{"type":"click"}},
                {"action":"route","pattern":"**/coord-shared","handler":{"type":"abort","reason":"failed"}}
            ]}),
        )
        .await
        .unwrap();
        assert!(registered.ok, "{registered:?}");
    }

    let reset = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"reset"}]}),
    )
    .await
    .unwrap();
    assert!(reset.ok, "{reset:?}");
    {
        let rt = runtime.lock().await;
        assert!(
            rt.route_registry
                .list()
                .iter()
                .any(|route| route.pattern == UrlPattern::Text("**/coord-shared".into())),
            "a route chat B also registered stays"
        );
        assert_eq!(rt.websocket_registry.route_count(), 1);
        let handlers = rt
            .locator_handlers
            .lock()
            .unwrap()
            .handlers()
            .iter()
            .map(|handler| handler.name.clone())
            .filter(|name| name.ends_with("-handler"))
            .collect::<Vec<_>>();
        assert_eq!(handlers, ["b-handler"]);
        assert_eq!(rt.init_scripts.len(), 1);
    }
    navigate_fixture(&b, &server, "nav-destination.html");
    assert_eq!(
        b.evaluate("[typeof window.__a, typeof window.__b].join()", false)
            .unwrap()
            .value,
        Some(json!("undefined,number"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_tab_opened_by_the_batch_and_then_taken_over_is_reported_without_url_or_title() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-new-tabs");
    open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let before = runtime.known_tab_ids();
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let takes_over = tokio::spawn({
        let runtime = runtime.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                {
                    let mut rt = runtime.lock().await;
                    let fresh = rt
                        .known_tab_ids()
                        .into_iter()
                        .find(|id| !before.contains(id));
                    if let Some(id) = fresh {
                        let loaded = rt.find_tab(&id).is_some_and(|tab| {
                            tab.get_title()
                                .is_ok_and(|title| title == "fresh private tab")
                        });
                        if loaded {
                            rt.tab_meta.entry(id.clone()).or_default().agent_access =
                                AgentAccess::UserOnly;
                            return id;
                        }
                    }
                }
                assert!(Instant::now() < deadline, "the batch never opened its tab");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });
    let report = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[
            {"action":"open_tab","url":"data:text/html,<title>fresh private tab</title>"},
            {"action":"wait_seconds","seconds":1.0}
        ]}),
    )
    .await
    .unwrap();
    let fresh = takes_over.await.unwrap();
    let entry = report
        .new_tabs
        .iter()
        .find(|tab| tab.id == fresh)
        .unwrap_or_else(|| panic!("{report:?}"));
    assert_eq!((entry.url.as_str(), entry.title.as_str()), ("", ""));
    assert_eq!(report.tab_id, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_frame_wait_only_sees_frames_of_the_batch_tab() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let echo = WsEchoServer::start().await.unwrap();
    let server = FixtureServer::start().await.unwrap();
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-ws-wait");
    let a = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let b = open_project_tab(&mut runtime, Some("chat-b")).unwrap();
    for tab in [&a, &b] {
        navigate_fixture(tab, &server, "nav-destination.html");
    }
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let send = |tab: Arc<Tab>, text: &'static str| {
        let url = echo.url();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            tokio::task::spawn_blocking(move || {
                tab.evaluate(
                    &format!("new Promise(done => {{ const socket = new WebSocket({url:?}); socket.onopen = () => socket.send({text:?}); socket.onmessage = event => done(event.data); }})"),
                    true,
                )
                .map(|_| ())
            })
            .await
            .unwrap()
            .unwrap();
        })
    };

    let other = send(b.clone(), "b-frame");
    let waited = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"wait_for_web_socket_frame","timeout_ms":2000}]}),
    )
    .await
    .unwrap();
    other.await.unwrap();
    assert!(
        !waited.ok,
        "another tab's frame must not satisfy the wait: {waited:?}"
    );

    let own = send(a.clone(), "a-frame");
    let seen = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"wait_for_web_socket_frame","timeout_ms":5000}]}),
    )
    .await
    .unwrap();
    own.await.unwrap();
    assert!(seen.ok, "{seen:?}");
    assert_eq!(
        seen.steps[0].data.as_ref().unwrap()["frame"]["data"],
        "a-frame"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn har_recording_skips_taken_over_tabs_and_warns_that_it_spans_other_chats() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let server = FixtureServer::start().await.unwrap();
    let profile = tempdir().unwrap();
    let mut runtime = project_runtime(&profile, "coord-har");
    let own = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let private = open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    for tab in [&own, &private] {
        navigate_fixture(tab, &server, "nav-destination.html");
    }
    let private_id = private.get_target_id().clone();
    let ownership = runtime.ownership.clone();
    let events = ownership.shell_events().unwrap().clone();
    hub_knows(&events, &private_id).await;
    {
        let meta = runtime.tab_meta.get_mut(&private_id).unwrap();
        meta.agent_access = AgentAccess::UserOnly;
        refact_lsp::refact_browser::shell::tab_state::sync_meta(&ownership, &private_id, meta);
    }
    let synced = Instant::now() + Duration::from_secs(2);
    while events.tab(&private_id).unwrap().agent_access != AgentAccess::UserOnly {
        assert!(
            Instant::now() < synced,
            "the takeover never reached the hub"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let fetch = |page: &str| {
        format!(
            "fetch({:?}).then(response => response.text()).then(text => text.length)",
            server.url(page)
        )
    };

    let started = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"start_har_recording"}]}),
    )
    .await
    .unwrap();
    assert!(started.ok, "{started:?}");
    assert!(
        started.steps[0].summary.contains("other chats use"),
        "{}",
        started.steps[0].summary
    );
    private.evaluate(&fetch("nav-source.html"), true).unwrap();
    let fetched = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"eval","expression":fetch("nav-destination.html")}]}),
    )
    .await
    .unwrap();
    assert!(fetched.ok, "{fetched:?}");
    let stopped = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[{"action":"stop_har_recording"}]}),
    )
    .await
    .unwrap();
    assert!(stopped.ok, "{stopped:?}");
    assert!(
        stopped.steps[0].summary.contains("other chats use"),
        "{}",
        stopped.steps[0].summary
    );
    let path = stopped.steps[0].data.as_ref().unwrap()["artifact"]["path"]
        .as_str()
        .unwrap()
        .to_string();
    let har: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let urls = har["log"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["request"]["url"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(
        urls.iter()
            .any(|url| url.ends_with("/nav-destination.html")),
        "{urls:?}"
    );
    assert!(
        urls.iter().all(|url| !url.contains("nav-source.html")),
        "the user's tab is not recorded: {urls:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn a_dialog_on_a_page_the_batch_opens_is_answered_while_the_user_watches() {
    use refact_lsp::refact_browser::visibility::LeaseKind;
    use std::sync::atomic::{AtomicBool, Ordering};
    if !e2e_enabled() {
        print_skip();
        return;
    }
    fn no_wake() {}
    let server = FixtureServer::start().await.unwrap();
    let profile = tempdir().unwrap();
    let mut runtime = launch_browser(&profile);
    let shutdown = Arc::new(AtomicBool::new(false));
    runtime.enable_project_visibility(shutdown.clone(), no_wake);
    runtime.reattach("project-browser:coord-alert");
    runtime
        .start_project_shell(shutdown, Arc::new(tokio::sync::Notify::new()))
        .unwrap();
    open_project_tab(&mut runtime, Some("chat-a")).unwrap();
    let ownership = runtime.ownership.clone();
    let browser = runtime.browser.clone();
    let before = browser
        .get_tabs()
        .lock()
        .unwrap()
        .iter()
        .map(|tab| tab.get_target_id().clone())
        .collect::<std::collections::HashSet<_>>();
    let runtime = Arc::new(tokio::sync::Mutex::new(runtime));
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = std::thread::spawn({
        let stop = stop.clone();
        move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            let tab = loop {
                let fresh = browser
                    .get_tabs()
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|tab| !before.contains(tab.get_target_id()))
                    .cloned();
                if let Some(tab) = fresh {
                    break tab;
                }
                assert!(Instant::now() < deadline, "the batch never opened its tab");
                std::thread::sleep(Duration::from_millis(5));
            };
            let lease = ownership
                .acquire_visibility(
                    ownership.connection_epoch(),
                    &tab,
                    LeaseKind::Viewer,
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap();
            let watched = ownership.viewer_attached(tab.get_target_id());
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(lease);
            watched
        }
    });
    let report = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","steps":[
            {"action":"open_tab","url":server.url("shell-agent-alert.html")},
            {"action":"eval","expression":"document.title"}
        ]}),
    )
    .await
    .unwrap();
    stop.store(true, Ordering::SeqCst);
    assert!(
        watcher.join().unwrap(),
        "the user was watching the tab before its dialog opened"
    );
    assert!(report.ok, "{report:?}");
    assert!(report
        .steps
        .iter()
        .all(|step| step.outcome.as_deref() != Some("dialog_pending")));
    assert_eq!(
        report.steps[1].data.as_ref().unwrap()["value"],
        "agent alert"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
async fn after_a_loss_every_chat_that_had_state_is_told_before_it_continues() {
    if !e2e_enabled() {
        print_skip();
        return;
    }
    let profile = tempdir().unwrap();
    let runtime = Arc::new(tokio::sync::Mutex::new(project_runtime(
        &profile,
        "coord-loss-per-chat",
    )));
    let eval = json!({"page_context":"none","steps":[{"action":"eval","expression":"1 + 1"}]});
    for chat in ["chat-a", "chat-b"] {
        let used = chat_batch(&runtime, chat, eval.clone()).await.unwrap();
        assert!(used.ok, "{used:?}");
    }
    let b_old = chat_batch(&runtime, "chat-b", eval.clone())
        .await
        .unwrap()
        .tab_id
        .unwrap();
    let generation = {
        let mut rt = runtime.lock().await;
        rt.fence_after_relaunch("test connection loss");
        rt.runtime_id.clone()
    };
    let lost = |report: &ExecutionReport| {
        report
            .recovery
            .as_ref()
            .is_some_and(|recovery| recovery.state_lost)
            && report.steps[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Old target ids"))
    };

    let a_lost = chat_batch(&runtime, "chat-a", eval.clone()).await.unwrap();
    assert!(lost(&a_lost), "{a_lost:?}");
    let a_back = chat_batch(
        &runtime,
        "chat-a",
        json!({"page_context":"none","acknowledge_session_generation":generation,"steps":[
            {"action":"open_tab"},
            {"action":"navigate","url":"data:text/html,<title>A again</title>"}
        ]}),
    )
    .await
    .unwrap();
    assert!(a_back.ok, "{a_back:?}");

    let b_lost = chat_batch(&runtime, "chat-b", eval.clone()).await.unwrap();
    assert!(
        lost(&b_lost),
        "chat A's acknowledgement must not answer for chat B: {b_lost:?}"
    );
    let b_old_target = chat_batch(
        &runtime,
        "chat-b",
        json!({"target":{"type":"id","id":b_old},"page_context":"none",
            "acknowledge_session_generation":generation,
            "steps":[{"action":"eval","expression":"1"}]}),
    )
    .await;
    assert!(
        b_old_target
            .as_ref()
            .is_err_and(|error| error.contains("old target ids")),
        "{b_old_target:?}"
    );
    let b_unpinned = chat_batch(
        &runtime,
        "chat-b",
        json!({"page_context":"none","acknowledge_session_generation":generation,
            "steps":[{"action":"navigate","url":"data:text/html,<title>B again</title>"}]}),
    )
    .await
    .unwrap();
    assert!(
        !b_unpinned.ok
            && b_unpinned.steps[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("open_tab")),
        "{b_unpinned:?}"
    );
    let b_back = chat_batch(
        &runtime,
        "chat-b",
        json!({"page_context":"none","steps":[
            {"action":"open_tab"},
            {"action":"navigate","url":"data:text/html,<title>B again</title>"}
        ]}),
    )
    .await
    .unwrap();
    assert!(b_back.ok, "{b_back:?}");
    assert_ne!(b_back.tab_id, a_back.tab_id);

    let a_after = chat_batch(&runtime, "chat-a", eval.clone()).await.unwrap();
    assert!(
        a_after.ok,
        "chat B's recovery leaves chat A alone: {a_after:?}"
    );
    assert_eq!(a_after.tab_id, a_back.tab_id);
    let newcomer = chat_batch(&runtime, "chat-c", eval).await.unwrap();
    assert!(
        newcomer.ok,
        "a chat that had no state before the loss is not told it lost any: {newcomer:?}"
    );
}
