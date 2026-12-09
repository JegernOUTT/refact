//! Test fixtures shared by core's agent tests and `refact-agents-rt`'s (moved down from
//! `agents::tests`).

use std::sync::Arc;

use tempfile::tempdir;

use crate::app_state::AppState;
use crate::chat::types::ChatSession;

pub async fn app_with_parent_session(
    parent_chat_id: &str,
) -> (
    std::sync::Arc<crate::global_context::GlobalContext>,
    AppState,
    Arc<tokio::sync::Mutex<ChatSession>>,
    tempfile::TempDir,
) {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let workspace = tempdir().expect("workspace");
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.path().to_path_buf()];
    {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    ..Default::default()
                },
                supports_agent: true,
                supports_tools: true,
                ..Default::default()
            }),
        );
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
    let app = AppState::from_gcx(gcx.clone()).await;
    let session = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
        parent_chat_id.to_string(),
    )));
    session.lock().await.work_project_root = Some(workspace.path().canonicalize().unwrap());
    app.chat
        .sessions
        .write()
        .await
        .insert(parent_chat_id.to_string(), session.clone());
    (gcx, app, session, workspace)
}
