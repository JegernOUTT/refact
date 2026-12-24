//! Scripts that read and edit a file which the user's editor has open.

use std::path::Path;
use std::sync::Arc;

use axum::{body::Body, http::Request, Router};
use hyper::service::Service;
use serde_json::{json, Value};
use tokio_util::task::AbortOnDropHandle;

use crate::app_state::{AppState, AppToolRegistry};
use crate::tools::file_edit::tool_update_textdoc::ToolUpdateTextDoc;
use crate::tools::tool_cat::ToolCat;
use crate::tools::tool_python::tests::{call, execute, fixture};
use crate::tools::tool_python::ToolPython;
use crate::tools::tools_description::Tool;

const CHAT: &str = "python-test";

/// Opens an editor that shows `text` for every file, and saves what it is given.
fn open_editor(app: &AppState, root: &Path, mut text: String) -> AbortOnDropHandle<()> {
    let request = json!({"client": "Zed", "roots": [root], "read": true, "write": true});
    let request = serde_json::from_value(request).unwrap();
    let mut stream = app.gcx.editor_links.open(CHAT, request).unwrap();
    let ready: Value = serde_json::from_str(&stream.ready()).unwrap();
    let path = format!(
        "/chats/{CHAT}/editor-link/{}/answer",
        ready["link_id"].as_str().unwrap()
    );
    let router = refact_lsp::http::routers::v1::make_v1_router(app.clone());
    let mut router: Router = router.with_state(app.clone());
    AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(frame) = stream.next().await {
            let event: Value = serde_json::from_str(&stream.send(frame).unwrap()).unwrap();
            if event["op"] == "write_text" {
                text = event["text"].as_str().unwrap().into();
                std::fs::write(event["path"].as_str().unwrap(), &text).unwrap();
            }
            let answer = json!({
                "token": ready["token"], "generation": ready["generation"], "id": event["id"],
                "ok": {"text": text},
            });
            let request = Request::post(&path)
                .header("content-type", "application/json")
                .body(Body::from(answer.to_string()))
                .unwrap();
            assert!(router.call(request).await.unwrap().status().is_success());
        }
    }))
}

/// Only the model can decide about the lines on disk that an edit loses.
#[tokio::test]
async fn difference_that_only_a_script_has_seen_still_stops_the_edit() {
    let (dir, mut app, _) = fixture().await;
    let tools = || -> Vec<Box<dyn Tool + Send>> {
        vec![
            Box::new(ToolPython::default()),
            Box::new(ToolCat {
                config_path: String::new(),
            }),
            Box::new(ToolUpdateTextDoc {
                config_path: String::new(),
            }),
        ]
    };
    app.tool_registry = Arc::new(AppToolRegistry::with_fixture_tool_factory(
        app.gcx.clone(),
        Arc::new(tools),
    ));
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    session.lock().await.thread.auto_approve_editing_tools = true;
    let root = dunce::canonicalize(dir.path().join("project")).unwrap();
    let file = root.join("a.txt");
    std::fs::write(&file, "one\nfrom a command\n").unwrap();
    let _editor = open_editor(&app, &root, "one\nunsaved\n".into());

    let look = format!("r = await cat(paths={file:?})\n");
    let edit = format!(
        "e = await update_textdoc(path={file:?}, old_str='one', replacement='1', multiple=False)\n\
         print('edited' if e['ok'] else e['error'])\n"
    );
    let content = "print(r['files'][0]['content'])\n";
    let start = "print(r['text'][:80])\n";
    let end = "print(r['text'].split('from a command')[1])\n";
    let whole = "print(r['text'])\n";
    for (scripts, edited) in [
        (vec![format!("{look}{edit}")], false),
        (vec![format!("{look}{content}"), edit.clone()], false),
        (vec![format!("{look}{start}"), edit.clone()], false),
        (vec![format!("{look}{end}"), edit.clone()], false),
        (vec![format!("{look}{whole}{edit}")], false),
        (vec![edit.clone()], true),
    ] {
        let mut text = String::new();
        for script in &scripts {
            let id = uuid::Uuid::new_v4().to_string();
            let messages = execute(app.clone(), &[call(&id, script, false)]).await;
            text = messages[0].content.content_text_only();
        }
        assert_eq!(text.contains("edited"), edited, "{scripts:#?}\n{text}");
        let kept = std::fs::read_to_string(&file).unwrap() == "one\nfrom a command\n";
        assert_eq!(kept, !edited, "{scripts:#?}\n{text}");
        assert_eq!(text.contains("has not read both texts"), !edited, "{text}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1\nunsaved\n");
}
