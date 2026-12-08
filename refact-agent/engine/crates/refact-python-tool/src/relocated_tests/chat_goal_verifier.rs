//! `chat::goal_verifier` tests that run real Python, relocated from `refact-lsp`.
use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc};

use refact_chat_api::ThreadParams;
use serde_json::json;

use crate::chat::goal_verifier::{
    execute_verifier_tools, verifier_tool_calls, verifier_tool_thread, verifier_tool_turn,
};
use crate::chat::stream_core::ChoiceFinal;
use crate::yaml_configs::mode_scope::ScopeBinding;

#[tokio::test]
async fn verifier_python_is_isolated_and_only_computes_in_the_accepted_scope() {
    let (dir, app, _) = crate::tools::tool_python::tests::fixture().await;
    let app = crate::tools::tool_python::tests::with_tools(app);
    let root = dir.path().join("project");
    let mode_dir = root.join(".refact/modes");
    std::fs::create_dir_all(&mode_dir).unwrap();
    std::fs::write(
        mode_dir.join("verifier_fixture.yaml"),
        "schema_version: 1
id: verifier_fixture
title: Verifier fixture
prompt: Fixture
tools: [python]
",
    )
    .unwrap();
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    *app.gcx.documents_state.workspace_folders.lock().unwrap() =
        vec![other.clone(), root.clone()];
    crate::yaml_configs::customization_registry::invalidate_all_registry_caches(
        app.gcx.clone(),
    )
    .await;
    let scope_root = dunce::canonicalize(&root).unwrap();
    crate::yaml_configs::customization_registry::tests::commit_project_registry(
        &app.gcx,
        &scope_root,
    )
    .await;
    let scope = ScopeBinding {
        project_root: Some(root.clone()),
        ..Default::default()
    };
    let thread = verifier_tool_thread(
        &ThreadParams {
            model: "model".into(),
            mode: "verifier_fixture".into(),
            ..Default::default()
        },
        "python-test",
        &scope,
        &app.gcx,
    );
    assert_ne!(thread.id, "python-test");
    assert!(
        crate::yaml_configs::mode_scope::committed_mode_config(
            &app.gcx,
            &scope.resolve(&app.gcx),
            &thread.mode,
            Some(&thread.model),
        )
        .await
        .is_some(),
        "the fixture mode must be committed in the accepted project"
    );
    assert_eq!(
        thread.admission_scope,
        Some(refact_chat_api::AdmissionScope::Project {
            root: root.clone()
        })
    );
    let choice = ChoiceFinal {
        content: "GOAL: MET".into(),
        tool_calls_raw: vec![
            json!({"id":"allowed", "function":{"name":"python", "arguments":{"code":"sum([6, 7, 8])"}}}),
            json!({"id":"shell", "function":{"name":"shell", "arguments":{}}}),
            json!({"id":"bg", "function":{"name":"python", "arguments":{"code":"99", "run_in_background":true}}}),
            json!({"id":"reset", "function":{"name":"python", "arguments":{"action":"hard_restart"}}}),
        ],
        ..Default::default()
    };
    let calls = verifier_tool_calls(&choice).unwrap();
    let messages = [verifier_tool_turn(choice, calls.clone())];
    let results = execute_verifier_tools(
        &app,
        &thread,
        "model",
        16384,
        &calls,
        &messages,
        Arc::new(AtomicBool::new(false)),
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    let result = |id| {
        results
            .iter()
            .find(|message| message.role == "tool" && message.tool_call_id == id)
            .unwrap()
    };
    assert_ne!(
        result("allowed").tool_failed,
        Some(true),
        "{}",
        result("allowed").content.content_text_only()
    );
    assert!(result("allowed").content.content_text_only().contains("21"));
    for id in ["shell", "bg", "reset"] {
        assert_eq!(result(id).tool_failed, Some(true));
    }
    assert!(app.chat.sessions.committed_session(&thread.id).is_none());
    let relative_workspace =
        PathBuf::from(".refact/trajectories/python-test/python").join(&thread.id);
    assert!(root.join(&relative_workspace).is_dir());
    assert!(!other.join(&relative_workspace).exists());
    app.python_tool.registry.drop_chat(&thread.id).await;
    app.runtime.tool_jobs.shutdown().await;
}
