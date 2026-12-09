//! Relocated from `refact-lsp`'s `src/tools/tool_mcp_search.rs` (`status_tests`): the status rows
//! come from live MCP sessions, which only this crate creates.

use std::sync::Arc;

use serde_json::json;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::tools::tool_mcp_search::unavailable_mcp_status_summary;

#[tokio::test]
async fn tool_mcp_status_is_filtered_and_does_not_render_secrets() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let context = Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            app,
            4096,
            1,
            false,
            vec![],
            "mcp-status".into(),
            None,
            "provider/model".into(),
            None,
            None,
        )
        .await,
    ));
    let path = "/tmp/mcp_http_status_fixture.yaml";
    let mut session = crate::integrations::mcp::session_mcp::SessionMCP::detached(path);
    session.launched_cfg =
        json!({"url":"https://user:password@example.com", "headers":{"Authorization":"secret"}});
    session.connection_status =
        crate::integrations::mcp::session_mcp::MCPConnectionStatus::Failed {
            message: "https://user:password@example.com Authorization: secret".into(),
        };
    gcx.integration_sessions
        .lock()
        .await
        .insert(path.into(), Arc::new(AMutex::new(Box::new(session))));
    let text = unavailable_mcp_status_summary(&context).await;
    assert_eq!(text, " 1 MCP server(s) have no usable connection or catalog: http_status_fixture — failed: connection or catalog unavailable. Their tools will appear once connected.");
    {
        let mut loaded = gcx.privacy_policy_load.write().unwrap();
        let mut policy = loaded.policy.as_ref().clone();
        policy.tool_access = serde_json::from_value(json!({"providers": {
            "provider": {"mcp": []}
        }}))
        .unwrap();
        loaded.policy = Arc::new(policy);
    }
    crate::privacy::publish_test_filename_inputs(&gcx);
    assert_eq!(unavailable_mcp_status_summary(&context).await, "");
    context.lock().await.tool_access_bypass = true;
    assert_eq!(unavailable_mcp_status_summary(&context).await, text);
    context.lock().await.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::Only(vec![
        "mcp_other_read".into(),
    ]));
    assert_eq!(unavailable_mcp_status_summary(&context).await, "");
    context.lock().await.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::Only(vec![
        "mcp_http_status_fixture_read".into(),
    ]));
    assert_eq!(unavailable_mcp_status_summary(&context).await, text);
    context.lock().await.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::None);
    assert_eq!(unavailable_mcp_status_summary(&context).await, "");
    gcx.integration_sessions.lock().await.clear();
    for path in ["/tmp/mcp_http_a.yaml", "/tmp/mcp_http_a_b.yaml"] {
        let session = crate::integrations::mcp::session_mcp::SessionMCP::detached(path);
        gcx.integration_sessions
            .lock()
            .await
            .insert(path.into(), Arc::new(AMutex::new(Box::new(session))));
    }
    context.lock().await.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::Only(vec![
        "mcp_http_a_b_x".into(),
    ]));
    assert_eq!(unavailable_mcp_status_summary(&context).await, "");
    context.lock().await.child_tool_ceiling = None;
    assert_eq!(unavailable_mcp_status_summary(&context).await,
        " 2 MCP server(s) have no usable connection or catalog: http_a — disconnected; http_a_b — disconnected. Their tools will appear once connected.");
    gcx.integration_sessions.lock().await.clear();
}
