//! Provider-level acceptance of the shared model-facing contract.
use super::*;
use crate::chat::prompts::BASE_SYSTEM_PROMPT;
use crate::subchat::{run_subchat, test_support::minimal_config, ToolsPolicy};
use crate::yaml_configs::mode_scope::ModeScope;

fn response(delta: Value, finish: &str) -> String {
    let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    let body = format!("data: {choice}\n\ndata: [DONE]\n\n");
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    )
}

#[tokio::test]
async fn root_and_restricted_child_share_the_provider_prefix_but_not_authority() {
    const ROOT: &str = "contract-wire-root";
    const CHILD: &str = "contract-wire-child";
    const CHILD_MODE: &str = "restricted_wire_fixture";
    const TASK: &str = "CHILD-TASK-899b read the fixture notes";
    const DENIED_GOAL: &str = "CHILD-GOAL-9bd3 must never be installed";
    let (_temp, app, workspace) = fixture().await;
    let mode = write_mode(&workspace, GOVERNED_MODE, GOVERNING_PROMPT, &[]);
    let yaml = std::fs::read_to_string(&mode).unwrap();
    std::fs::write(
        mode,
        yaml.replace("tools: [cat, tree]", "tools: [cat, tree, set_goal]"),
    )
    .unwrap();
    let child_mode = write_mode(&workspace, CHILD_MODE, "Child mode guidance", &[]);
    let yaml = std::fs::read_to_string(&child_mode).unwrap();
    std::fs::write(
        child_mode,
        yaml.replace("tools: [cat, tree]", "tools: [cat]"),
    )
    .unwrap();
    publish(&app).await;
    let (respond, responses) = tokio::sync::mpsc::unbounded_channel();
    let mut provider =
        provider_with_responses(&app, "model-contract-wire", true, Some(responses)).await;
    let root = chat(
        &app,
        ROOT,
        GOVERNED_MODE,
        &provider.model_id,
        false,
        Some(&workspace),
    )
    .await;
    root.lock().await.active_command.allowed_tools =
        vec!["cat".into(), "tree".into(), "set_goal".into()];
    respond
        .send(response(json!({"content":"done"}), "stop"))
        .unwrap();
    let turn = spawn_turn(&app, &root).await;
    let root_request = provider.next_request("the ordinary root turn").await;
    finish(turn).await;
    assert_eq!(root.lock().await.runtime.state, SessionState::Idle);

    let mut config = minimal_config(CHILD, ROOT);
    config.model = provider.model_id.clone();
    config.mode = CHILD_MODE.into();
    config.tools = ToolsPolicy::Only(vec!["cat".into()]);
    config.n_ctx = 32768; // Same window as the captured fake provider model.
    config.max_steps = 3;
    config.bound_scope = Some(ModeScope::Project(workspace));
    let gcx = app.gcx.clone();
    let mut child = AbortOnDropHandle::new(tokio::spawn(async move {
        run_subchat(
            gcx,
            vec![ChatMessage::new("user".into(), TASK.into())],
            config,
        )
        .await
    }));
    let child_request = tokio::select! {
        request = provider.next_request("restricted child turn") => request,
        ended = &mut child => panic!("child exited before its first request: {:?}", ended.unwrap().err()),
    };
    for request in [&root_request, &child_request] {
        assert_eq!(request["model"], root_request["model"]);
        assert_eq!(governing_system_prompt(request), BASE_SYSTEM_PROMPT);
        assert_eq!(
            transcript(request)
                .iter()
                .filter(|(role, _)| role == "system")
                .count(),
            1
        );
    }
    let tools = root_request["tools"]
        .as_array()
        .expect("root native declarations");
    assert_eq!(
        tools,
        child_request["tools"]
            .as_array()
            .expect("child native declarations")
    );
    let native = |name: &str| tools.iter().find(|tool| tool["function"]["name"] == name);
    let python = native("python").expect("python must be declared");
    assert_eq!(
        python["function"]["parameters"]["properties"]["code"]["type"],
        "string"
    );
    let guidance = python["function"]["description"].as_str().unwrap();
    assert!(guidance.contains("help('git?')") && guidance.contains("await git('status')"));
    let goal = native("set_goal").expect("the native goal tool must be declared");
    assert_eq!(
        goal["function"]["parameters"]["properties"]["content"]["type"],
        "string"
    );
    for forbidden in ["cat", "tree", "mcp_tool_search", "mcp_call"] {
        assert!(
            native(forbidden).is_none(),
            "{forbidden} exposed directly: {tools:?}"
        );
    }
    assert!(tools.iter().all(|tool| !tool["function"]["name"]
        .as_str()
        .unwrap()
        .starts_with("mcp_")));
    assert!(
        wire_context(&child_request, "user").contains(TASK),
        "{child_request}"
    );
    let child_names = available_names(&child_request);
    assert!(
        child_names.contains("python") && child_names.contains("cat"),
        "{child_request}"
    );
    assert!(
        !child_names.contains("set_goal") && !child_names.contains("tree"),
        "{child_request}"
    );
    let root_names = available_names(&root_request);
    assert!(
        root_names.contains("python")
            && root_names.contains("cat")
            && root_names.contains("set_goal")
            && root_names.contains("tree"),
        "{root_request}"
    );
    assert!(!root_request.to_string().contains(TASK), "{root_request}");

    respond
        .send(response(
            json!({"tool_calls":[
                {"index":0,"id":"denied-native-goal","type":"function","function":{
                    "name":"set_goal","arguments":json!({"content": DENIED_GOAL}).to_string()
                }},
                {"index":1,"id":"undeclared-cat","type":"function","function":{
                    "name":"cat","arguments":json!({"paths":"notes.txt"}).to_string()
                }}
            ]}),
            "tool_calls",
        ))
        .unwrap();
    let after_attempt = tokio::select! {
        request = provider.next_request("child after its rejected tool batch") => request,
        ended = &mut child => panic!("child exited before reporting rejected tools: {:?}", ended.unwrap().err()),
    };
    let result_for = |id: &str| {
        after_attempt["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
            .unwrap_or_else(|| panic!("missing result for {id}: {after_attempt}"))
    };
    let denied = text(&result_for("denied-native-goal")["content"]);
    assert!(
        denied.contains("Tool `set_goal` is unavailable: not granted in this execution scope"),
        "{denied}"
    );
    let undeclared = text(&result_for("undeclared-cat")["content"]);
    assert!(
        undeclared.contains("Tool `cat` does not exist as a direct tool"),
        "{undeclared}"
    );
    let recovery = |text: &str| {
        let (_, notice) = text.split_once('\n').unwrap();
        serde_json::from_str::<Value>(notice).unwrap()["recovery"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(recovery(&denied).contains("Do not retry or reroute"));
    assert!(!recovery(&denied).contains("available_tools()"));
    assert!(recovery(&undeclared).contains("available_tools()"));
    assert!(recovery(&undeclared).contains("Do not repeat this direct call"));
    respond
        .send(response(json!({"content":"done"}), "stop"))
        .unwrap();
    let child = tokio::time::timeout(TIMEOUT, child)
        .await
        .expect("child did not finish")
        .unwrap()
        .unwrap();
    assert!(!child.aborted);
    for id in ["denied-native-goal", "undeclared-cat"] {
        let result = child
            .messages
            .iter()
            .find(|m| m.role == "tool" && m.tool_call_id == id)
            .unwrap();
        assert_eq!(result.tool_failed, Some(true), "{id}");
    }
    assert!(
        root.lock().await.goal.is_none(),
        "the root acquired the child's rejected goal"
    );
    let state = app
        .chat
        .sessions
        .read()
        .await
        .get(CHILD)
        .cloned()
        .expect("stateful child session");
    assert!(
        state.lock().await.goal.is_none(),
        "the rejected goal mutated the child"
    );
}
