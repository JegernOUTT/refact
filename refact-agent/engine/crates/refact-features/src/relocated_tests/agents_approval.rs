//! `agents::approval` tests that write through the App tool, relocated from `refact-lsp` with
//! apps.
use crate::agents::approval::tests::fixture;
use crate::call_validation::ChatToolCall;

#[cfg(unix)]
#[tokio::test]
async fn child_app_write_needs_no_human_approval() {
    // `fixture` is core's: install this crate and the test tool catalog it runs the App tool with.
    refact_integrations_rt::install();
    refact_agents_rt::install();
    crate::install();
    crate::test_tools::install();
    let fixture = fixture().await;
    let mut config = fixture
        .app
        .agent_executions
        .saved_config(&fixture.agent_id)
        .unwrap();
    config.tools = refact_lsp::subchat::ToolsPolicy::Only(vec!["app".into()]);
    fixture
        .app
        .agent_executions
        .remember_config(&fixture.agent_id, config);
    // The context captured the original shell-only ceiling at construction.
    fixture.ccx.lock().await.child_tool_ceiling =
        Some(refact_lsp::subchat::ToolsPolicy::Only(vec!["app".into()]));
    // Parent policy must independently allow the App; user-facing catalog
    // augmentation does not grant authority to a child.
    let gcx = fixture.app.gcx.clone();
    let mut modes = crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
        .await
        .unwrap();
    modes.modes.insert(
        "agent".into(),
        serde_yaml::from_str(
            "schema_version: 1\nid: agent\ntools: [shell, process_start, app, agent_approval]\n",
        )
        .unwrap(),
    );
    gcx.project_registry_cache
        .write()
        .unwrap()
        .insert(fixture.dir.path().to_path_buf(), modes);
    let created = crate::apps::execute(
        &fixture.app,
        crate::apps::Caller::Host,
        crate::apps::Command::Create {
            slug: "human-child".into(),
            name: "Human child".into(),
        },
    )
    .await
    .unwrap();
    let app_id: uuid::Uuid = serde_json::from_value(created["manifest"]["app_id"].clone()).unwrap();
    let parent = fixture.app.chat.sessions.read().await["parent"].clone();
    let mut workspace = refact_chat_api::AppWorkspace::empty();
    workspace.bindings.push(refact_chat_api::AppBinding {
        binding_id: uuid::Uuid::new_v4(),
        app_id,
        params: serde_json::Map::new(),
        state: serde_json::Map::new(),
    });
    {
        let mut parent = parent.lock().await;
        parent.thread.auto_approve_dangerous_commands = true;
        parent.thread.app_workspace =
            Some(refact_chat_api::StoredAppWorkspace::Supported(workspace));
    }
    let call: ChatToolCall = serde_json::from_value(serde_json::json!({
        "id":"app-write", "type":"function", "function":{"name":"app", "arguments":serde_json::json!({
            "action":"write_file", "app_id":app_id, "path":"ui/index.html", "content":"human approved",
            "expected_revision":created["revision"]
        }).to_string()}
    })).unwrap();
    let result = fixture.execute(&call).await.unwrap();
    assert!(
        result
            .messages
            .iter()
            .all(|message| message.tool_failed != Some(true)),
        "child App write failed"
    );
    crate::apps::runtimes(&fixture.app.gcx).shutdown().await;
}
