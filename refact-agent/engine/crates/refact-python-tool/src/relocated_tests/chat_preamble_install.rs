//! A `chat::generation` preamble test that runs real Python, relocated from `refact-lsp`. Its
//! fixture is core's `chat::preamble_install_fixture`, shared with `chat/preamble_install_tests.rs`.
use std::sync::Arc;

use serde_json::{json, Value};

use crate::chat::preamble_install_fixture::{
    commit_registry, fixture, new_session, provider_with_responses, publish, queued_send, register,
    wait_for_turn_end, write_mode, GOVERNED_MODE, GOVERNING_PROMPT,
};

#[tokio::test]
async fn r11_send_retains_committed_mode_for_nested_python_status() {
    // `fixture` is core's: install the Python runtime and the builtin tools this test runs.
    crate::install_for_tests();
    let (_temp, mut app, root) = fixture().await;
    // The unit-test executable cannot run the engine's --python-worker entry point.
    app.python_tool = Arc::new(crate::python_tool::PythonToolRuntime {
        registry: crate::python_tool::registry::KernelRegistry::new(
            crate::python_tool::registry::WorkerBackend::InThread,
        ),
        ..Default::default()
    });
    let mode = write_mode(&root, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    let yaml = std::fs::read_to_string(&mode).unwrap();
    std::fs::write(&mode, yaml.replace("tools: [cat, tree]", "tools: [python]")).unwrap();
    // A valid legacy project opt-out cannot suppress a live canonical Python call.
    std::fs::write(
        root.join(".refact/coordination.yaml"),
        "python_tool_enabled: false\n",
    )
    .unwrap();
    publish(&app).await;
    commit_registry(&app, &root).await;
    let (respond, responses) = tokio::sync::mpsc::unbounded_channel();
    let mut provider =
        provider_with_responses(&app, "r11-real-python-send", true, Some(responses)).await;
    let session = register(
        &app,
        new_session(
            "r11-real-python-send",
            GOVERNED_MODE,
            &provider.model_id,
            false,
            Some(&root),
        ),
    )
    .await;
    let sse = |delta: Value, finish: &str| {
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        let body = format!("data: {choice}\n\ndata: [DONE]\n\n");
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    };
    queued_send(&app, &session, "r11-python-send").await;
    let first = provider.next_request("the admitted Python turn").await;
    assert_eq!(
        first["tools"],
        json!(crate::tools::tools_list::provider_tool_specs(true))
    );
    let arguments = json!({"code":"s = await engine('session.status')\nassert s['data']['status'] == 'running'\nprint('r11-mode-policy-ok')"}).to_string();
    respond.send(sse(json!({"tool_calls":[{"index":0,"id":"call-r11-python","type":"function","function":{"name":"python","arguments":arguments}}]}), "tool_calls")).unwrap();
    let second = provider
        .next_request("the Python result under the admitted scope")
        .await;
    let result = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "call-r11-python")
        .expect("same assistant tool call result");
    assert!(
        result["content"].to_string().contains("r11-mode-policy-ok"),
        "{result}"
    );
    respond
        .send(sse(json!({"content":"done"}), "stop"))
        .unwrap();
    wait_for_turn_end(&session).await;
}
