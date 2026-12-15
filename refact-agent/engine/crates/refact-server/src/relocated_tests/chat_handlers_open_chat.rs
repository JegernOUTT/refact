//! A chat-handler test that saves through the customization editor's HTTP handler, relocated from
//! `refact-lsp` (`chat/handlers/open_chat_tests.rs`).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::json;

use crate::chat::open_chat_buddy_fixture::{app_with_workspace, create_at, seed_model};

#[tokio::test]
async fn fresh_chat_ignores_non_mode_editor_save_but_not_mode_removal() {
    use crate::http::routers::v1::customization_editor;
    use crate::client_state::refresh;
    use notify::{Event, EventKind};

    // Core's fixture, with this crate's server and runtimes installed first.
    crate::install_for_tests();
    let (workspace, app) = app_with_workspace().await;
    let model = seed_model(&app).await;
    let mode = "fresh-admission-mode";
    let mode_path = workspace
        .path()
        .join(".refact/modes")
        .join(format!("{mode}.yaml"));
    std::fs::create_dir_all(mode_path.parent().unwrap()).unwrap();
    std::fs::write(&mode_path, format!("schema_version: 1\nid: {mode}\n")).unwrap();
    refresh::publish_current_modes_for_test(&app.gcx).await;

    let config = json!({"scope":"global",
        "config":{"schema_version":1,"id":"unrelated-agent"}});
    let response = customization_editor::handle_v1_customization_save(
        State(app.clone()),
        Path(("subagents".into(), "unrelated-agent".into())),
        config.to_string().into(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let request = |id: &str| json!({"client_request_id":id,"seed":{"model":model,"mode":mode}});
    let (status, body) = create_at(&app, "/v1/chats", request("after-editor")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!app.gcx.client_state_refresh.modes_publication_pending());

    std::fs::remove_file(&mode_path).unwrap();
    crate::files_in_workspace::file_watcher_event(
        Event::new(EventKind::Remove(notify::event::RemoveKind::File)).add_path(mode_path),
        Arc::downgrade(&app.gcx),
    )
    .await;
    assert!(app.gcx.client_state_refresh.modes_publication_pending());
    refresh::publish_current_modes_for_test(&app.gcx).await;
    let (status, body) =
        create_at(&app, "/v1/chats", request("removed-mode-after-publication")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "mode_unavailable");
    assert_eq!(app.chat.sessions.read().await.len(), 1);
}
