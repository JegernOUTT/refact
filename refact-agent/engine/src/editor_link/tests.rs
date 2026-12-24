use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hyper::body::HttpBody;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex as AMutex};
use tower::ServiceExt;

use super::*;
use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ChatToolCall, ContextEnum, PostprocessSettings};
use crate::chat::types::ThreadParams;
use crate::chat::tools::{check_tools_confirmation_reporting_auto, execute_tools, ExecuteToolsOptions};
use crate::file_activity::TOOL_ACTOR;
use crate::global_context::SharedGlobalContext;
use crate::postprocessing::pp_tool_results::{postprocess_tool_results, ToolBudget};
use crate::tools::tools_description::Tool;

#[derive(Clone, Copy)]
pub(crate) enum OnWrite {
    Save,
    KeepUnsaved,
    /// Changes the text, then saves it.
    Format(fn(&str) -> String),
    /// Does nothing and says so.
    Refuse(i64),
    /// Takes and saves the text, but the answer gets lost.
    SaveUnanswered,
    /// Neither acts nor answers.
    Hang,
    /// Does nothing, but claims to have written.
    OnlyConfirm,
    /// Saves the text, and then a command writes the file as well.
    SaveBeforeCommand(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Asked {
    pub id: String,
    pub op: String,
    pub path: PathBuf,
    pub text: String,
}

/// How long Zed collects file events before it looks at them.
const RELOAD_DELAY: Duration = Duration::from_millis(100);

struct Buffer {
    text: String,
    /// The text on disk that it was loaded from or saved as.
    saved: String,
}

pub(crate) struct Desk {
    /// The open files. As in Zed, a file stays open once it was asked for. When it changes on disk
    /// it is loaded again, but not at once and never over unsaved text.
    buffers: HashMap<PathBuf, Buffer>,
    pub reloads: bool,
    on_write: OnWrite,
    refuse_reads: Option<i64>,
    pub answer_reads: bool,
    /// What happens when so many more reads are answered.
    after_reads: Option<(usize, Box<dyn FnOnce(&mut Desk) + Send>)>,
    asked: Vec<Asked>,
}

impl Desk {
    fn buffer(&mut self, path: &Path) -> &mut Buffer {
        // Zed and JetBrains keep line endings and byte order mark apart, and Zed shows an empty
        // text for a file that does not exist.
        let disk = std::fs::read_to_string(path).unwrap_or_default();
        let disk = disk.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let load = || Buffer {
            text: disk.clone(),
            saved: disk.clone(),
        };
        let noticed = std::fs::metadata(path).is_ok_and(|file| {
            let age = file.modified().unwrap().elapsed();
            age.is_ok_and(|age| age >= RELOAD_DELAY)
        });
        let buffer = self.buffers.entry(path.into()).or_insert_with(load);
        if self.reloads && noticed && buffer.text == buffer.saved {
            *buffer = load();
        }
        buffer
    }

    fn answer(&mut self, asked: &Asked) -> Option<Result<Option<String>, LinkError>> {
        let refuse = |code| {
            Some(Err(LinkError::Refused {
                code,
                message: "not here".into(),
            }))
        };
        if asked.op == "read_text" {
            if let Some(code) = self.refuse_reads {
                return refuse(code);
            }
            let text = self.buffer(&asked.path).text.clone();
            let answer = self.answer_reads.then_some(Ok(Some(text)));
            if let Some((left, what)) = self.after_reads.take() {
                match left {
                    1 => what(self),
                    _ => self.after_reads = Some((left - 1, what)),
                }
            }
            return answer;
        }
        let text = match self.on_write {
            OnWrite::Refuse(code) => return refuse(code),
            OnWrite::Hang => return None,
            OnWrite::OnlyConfirm => return Some(Ok(None)),
            OnWrite::Format(format) => format(&asked.text),
            _ => asked.text.clone(),
        };
        self.buffer(&asked.path).text = text;
        if !matches!(self.on_write, OnWrite::KeepUnsaved) {
            self.save(&asked.path);
        }
        if let OnWrite::SaveBeforeCommand(text) = self.on_write {
            std::fs::write(&asked.path, text).unwrap();
        }
        (!matches!(self.on_write, OnWrite::SaveUnanswered)).then_some(Ok(None))
    }

    pub fn types(&mut self, path: &Path, text: &str) {
        self.buffer(path).text = text.into();
    }

    fn save(&mut self, path: &Path) {
        let buffer = self.buffers.get_mut(path).unwrap();
        buffer.saved = buffer.text.clone();
        let mut text = buffer.text.clone();
        if std::fs::read_to_string(path).is_ok_and(|disk| disk.contains("\r\n")) {
            text = text.replace('\n', "\r\n");
        }
        std::fs::write(path, text).unwrap();
    }
}

/// An editor that serves a chat and does what the test tells it to.
pub(crate) struct Editor {
    link: Arc<EditorLink>,
    desk: Arc<Mutex<Desk>>,
    count: watch::Receiver<usize>,
    task: tokio::task::JoinHandle<()>,
}

impl Editor {
    pub fn open(gcx: &SharedGlobalContext, chat_id: &str, root: &Path) -> Self {
        let request = LinkRequest {
            client: "Zed".into(),
            roots: vec![root.to_owned()],
            read: true,
            write: true,
        };
        Self::run(gcx.editor_links.open(chat_id, request).unwrap())
    }

    fn run(mut stream: LinkStream) -> Self {
        let link = stream.link.clone();
        let desk = Arc::new(Mutex::new(Desk {
            buffers: HashMap::new(),
            reloads: true,
            on_write: OnWrite::Save,
            refuse_reads: None,
            answer_reads: true,
            after_reads: None,
            asked: Vec::new(),
        }));
        let (asked, count) = watch::channel(0);
        let task = tokio::spawn({
            let desk = desk.clone();
            async move {
                while let Some(frame) = stream.next().await {
                    let Some(event) = stream.send(frame) else {
                        continue;
                    };
                    let event: Value = serde_json::from_str(&event).unwrap();
                    let text = |name: &str| event[name].as_str().unwrap_or_default().to_owned();
                    let request = Asked {
                        id: text("id"),
                        op: if event["type"] == "cancel" {
                            "cancel".into()
                        } else {
                            text("op")
                        },
                        path: text("path").into(),
                        text: text("text"),
                    };
                    let answer = {
                        let mut desk = desk.lock();
                        desk.asked.push(request.clone());
                        (request.op != "cancel")
                            .then(|| desk.answer(&request))
                            .flatten()
                    };
                    if let Some(answer) = answer {
                        stream.link.answer(&request.id, answer);
                    }
                    asked.send_modify(|count| *count += 1);
                }
            }
        });
        Self {
            link,
            desk,
            count,
            task,
        }
    }

    pub fn types(&self, path: &Path, text: &str) {
        self.desk.lock().types(path, text);
    }

    /// Lets something happen right after the editor has answered `count` more reads.
    pub fn after_reads(&self, count: usize, what: impl FnOnce(&mut Desk) + Send + 'static) {
        self.desk.lock().after_reads = Some((count, Box::new(what)));
    }

    /// The user discards the unsaved changes.
    pub fn reverts(&self, path: &Path) {
        let mut desk = self.desk.lock();
        let buffer = desk.buffer(path);
        buffer.text = buffer.saved.clone();
    }

    pub fn closes(&self, path: &Path) {
        self.desk.lock().buffers.remove(path);
    }

    /// Like an editor that looks at the disk only when its window gets the focus.
    pub fn reloads(&self, reloads: bool) {
        self.desk.lock().reloads = reloads;
    }

    pub fn saves(&self, path: &Path) {
        self.desk.lock().save(path);
    }

    pub fn shows(&self, path: &Path) -> Option<String> {
        let desk = self.desk.lock();
        desk.buffers.get(path).map(|buffer| buffer.text.clone())
    }

    pub fn on_write(&self, what: OnWrite) {
        self.desk.lock().on_write = what;
    }

    pub fn refuses_reads(&self, code: Option<i64>) {
        self.desk.lock().refuse_reads = code;
    }

    pub fn stops_answering_reads(&self) {
        self.desk.lock().answer_reads = false;
    }

    pub fn answers_late(&self, id: &str) -> bool {
        self.link.answer(id, Ok(None))
    }

    pub fn asked(&self) -> Vec<Asked> {
        self.desk.lock().asked.clone()
    }

    pub fn writes(&self) -> Vec<Asked> {
        let asked = self.asked().into_iter();
        asked.filter(|asked| asked.op == "write_text").collect()
    }

    /// Waits for one more write than there has been so far.
    pub async fn receives_a_write(&mut self) {
        let known = self.writes().len();
        while self.writes().len() == known {
            self.count.changed().await.unwrap();
        }
    }

    /// Runs an edit whose write is received and never answered until the engine gives up. Time
    /// stands still only from there on, since waiting for a file lock takes real time.
    pub async fn lets_time_out<T>(&mut self, edit: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(edit);
        tokio::select! {
            _ = &mut edit => panic!("the write was answered"),
            _ = self.receives_a_write() => {}
        }
        tokio::time::pause();
        let result = edit.await;
        tokio::time::resume();
        result
    }

    /// Waits until there have been more requests than `known`.
    pub async fn is_asked_again(&mut self, known: usize) {
        while self.asked().len() <= known {
            self.count.changed().await.unwrap();
        }
    }

    /// Whether the link still asks about files that changed on disk.
    pub fn is_being_asked(&self) -> bool {
        !self.link.state.lock().changed.is_empty()
    }

    /// The connection breaks: the engine loses its stream.
    pub async fn disconnects(&self) {
        self.task.abort();
        while self.link.is_open() {
            tokio::task::yield_now().await;
        }
    }
}

/// Hands the results of a tool to its chat, and returns what the model gets to read.
pub(crate) fn deliver(mut messages: Vec<ChatMessage>) -> String {
    crate::file_activity::publish_visible_reads(&mut messages);
    let texts = messages.iter().map(|message| match &message.content {
        ChatContent::ContextFiles(files) => {
            let files = files.iter().map(|file| file.file_content.clone());
            files.collect::<Vec<_>>().join("\n")
        }
        content => match message.extra.get("edit_result") {
            Some(result) => result["model_content"].as_str().unwrap().to_string(),
            None => content.content_text_only(),
        },
    });
    texts.collect::<Vec<_>>().join("\n")
}

/// A chat whose tools run the way the engine runs them.
pub(crate) struct Chat {
    pub id: String,
    pub gcx: SharedGlobalContext,
    ccx: Arc<AMutex<AtCommandsContext>>,
}

impl Chat {
    pub async fn new(gcx: &SharedGlobalContext) -> Self {
        let id = format!("chat-{}", Uuid::new_v4());
        let ccx = AtCommandsContext::new_from_app(
            AppState::from_gcx(gcx.clone()).await,
            32768,
            20,
            false,
            vec![],
            id.clone(),
            None,
            "test-model".to_string(),
            None,
            None,
        )
        .await;
        Self {
            id,
            gcx: gcx.clone(),
            ccx: Arc::new(AMutex::new(ccx)),
        }
    }

    pub async fn run<F: std::future::Future>(&self, tool: F) -> F::Output {
        let tool = in_chat(self.id.clone(), tool);
        TOOL_ACTOR.scope(self.id.clone(), tool).await
    }

    /// What the model gets to read from a tool call.
    pub async fn call(&self, tool: impl Tool, args: Value) -> Result<String, String> {
        Ok(deliver(self.execute(tool, args).await?))
    }

    /// Runs a tool, but keeps the result from the chat.
    pub async fn execute(
        &self,
        mut tool: impl Tool,
        args: Value,
    ) -> Result<Vec<ChatMessage>, String> {
        let args: HashMap<String, Value> = serde_json::from_value(args).unwrap();
        let call_id = "call".to_string();
        self.run(async {
            let (_, results) = tool.tool_execute(self.ccx.clone(), &call_id, &args).await?;
            let (mut files, mut messages) = (Vec::new(), Vec::new());
            for result in results {
                match result {
                    ContextEnum::ContextFile(file) => files.push(file),
                    ContextEnum::ChatMessage(message) => messages.push(message),
                }
            }
            let budget = ToolBudget {
                tokens_for_code: 16000,
                tokens_for_text: 4000,
            };
            let settings = PostprocessSettings::default();
            let messages = postprocess_tool_results(
                self.gcx.clone(),
                None,
                messages,
                files,
                budget,
                settings,
                &[],
            );
            Ok(messages.await)
        })
        .await
    }

    pub async fn cat(&self, path: &Path) -> String {
        let cat = crate::tools::tool_cat::ToolCat {
            config_path: String::new(),
        };
        self.call(cat, json!({"paths": path})).await.unwrap()
    }

    pub async fn edit(&self, path: &Path, old: &str, new: &str) -> Result<String, String> {
        let update = crate::tools::file_edit::tool_update_textdoc::ToolUpdateTextDoc {
            config_path: String::new(),
        };
        self.call(
            update,
            json!({"path": path, "old_str": old, "replacement": new}),
        )
        .await
    }
}

pub(crate) struct Workspace {
    pub root: PathBuf,
    pub gcx: SharedGlobalContext,
    _dir: tempfile::TempDir,
}

impl Workspace {
    pub async fn new() -> Self {
        let dir = crate::test_paths::tempdir();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        Self {
            root,
            gcx,
            _dir: dir,
        }
    }

    pub fn file(&self, name: &str, text: impl AsRef<[u8]>) -> PathBuf {
        let path = self.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// The engine's file watcher notices a change of `path`.
    pub async fn watcher_reports(&self, path: &Path) {
        let kind = notify::EventKind::Modify(notify::event::ModifyKind::Any);
        let event = notify::Event::new(kind).add_path(path.to_owned());
        crate::files_in_workspace::file_watcher_event(event, Arc::downgrade(&self.gcx)).await;
    }

    pub fn outside(&self, name: &str, text: &str) -> PathBuf {
        let path = self._dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path
    }
}

fn request(root: &Path) -> LinkRequest {
    LinkRequest {
        client: "Zed".into(),
        roots: vec![root.to_owned()],
        read: true,
        write: true,
    }
}

fn linked(stream: &LinkStream, path: &Path) -> LinkedPath {
    stream.link.locate(path).unwrap()
}

#[tokio::test]
async fn second_link_is_refused_and_first_keeps_working() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let editor = Editor::open(&ws.gcx, "chat", &ws.root);
    let second = ws.gcx.editor_links.open("chat", request(&ws.root));
    assert!(matches!(second, Err(OpenError::Exists)));
    let chat = in_chat("chat".into(), async {
        ws.gcx.editor_links.current().unwrap()
    });
    let link = chat.await;
    let path = link.locate(&file).unwrap();
    assert_eq!(link.read_text(&path).await.unwrap(), "one\n");

    editor.disconnects().await;
    assert!(ws.gcx.editor_links.get("chat").is_none());
    assert!(ws.gcx.editor_links.open("chat", request(&ws.root)).is_ok());
}

#[tokio::test]
async fn ending_chat_a_leaves_chat_b_link_alive() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let app = AppState::from_gcx(ws.gcx.clone()).await;
    let a = Editor::open(&ws.gcx, "a", &ws.root);
    let b = Editor::open(&ws.gcx, "b", &ws.root);
    crate::automation::end_chat(&app, "a");
    assert!(!a.link.is_open());
    let path = a.link.locate(&file).unwrap();
    assert!(matches!(
        a.link.read_text(&path).await,
        Err(LinkError::NotSent(_))
    ));
    assert_eq!(b.link.read_text(&path).await.unwrap(), "one\n");
}

#[tokio::test]
async fn dropped_stream_fails_undispatched_as_not_sent_and_dispatched_as_unknown() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let mut stream = ws.gcx.editor_links.open("chat", request(&ws.root)).unwrap();
    let link = stream.link.clone();
    let path = linked(&stream, &file);
    let sent = link.write_text(&path, "two\n");
    let queued = link.write_text(&path, "three\n");
    tokio::pin!(sent, queued);
    assert!(futures::poll!(&mut sent).is_pending());
    let frame = stream.next().await.unwrap();
    assert!(stream.send(frame).unwrap().contains("two"));
    assert!(futures::poll!(&mut queued).is_pending());
    // Taken from the queue, but the connection breaks before it is sent.
    let _unsent = stream.next().await.unwrap();
    drop(stream);
    assert!(matches!(sent.await, Err(LinkError::Unknown(_))));
    assert!(matches!(queued.await, Err(LinkError::NotSent(_))));
}

#[tokio::test]
async fn requests_that_time_out_unsent_are_never_sent() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    tokio::time::pause();
    let mut stream = ws.gcx.editor_links.open("chat", request(&ws.root)).unwrap();
    let path = linked(&stream, &file);
    let result = stream.link.write_text(&path, "two\n").await;
    assert!(matches!(result, Err(LinkError::NotSent(_))), "{result:?}");
    let frame = stream.next().await.unwrap();
    assert_eq!(stream.send(frame), None);
    assert!(stream.link.refuse_write_in_doubt(&path).is_ok());
}

#[tokio::test]
async fn silent_editor_is_not_waited_for_again_at_full_length() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    tokio::time::pause();
    let editor = Editor::open(&ws.gcx, "chat", &ws.root);
    let path = editor.link.locate(&file).unwrap();
    editor.stops_answering_reads();
    let timed = |link: Arc<EditorLink>| {
        let path = path.clone();
        async move {
            let started = tokio::time::Instant::now();
            assert!(link.read_text(&path).await.is_err());
            started.elapsed()
        }
    };
    assert!(timed(editor.link.clone()).await >= READ_DEADLINE);
    assert!(timed(editor.link.clone()).await < READ_DEADLINE / 5);
    let asked: Vec<_> = editor.asked().into_iter().map(|asked| asked.op).collect();
    assert_eq!(asked[..2], ["read_text", "cancel"]);
    editor.answers_late("1");
    assert!(timed(editor.link.clone()).await >= READ_DEADLINE);
}

async fn respond(app: &AppState, uri: &str, body: Value) -> axum::response::Response {
    let request = Request::post(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    crate::http::routers::make_refact_http_server(app.clone())
        .oneshot(request)
        .await
        .unwrap()
}

async fn event(body: &mut axum::body::BoxBody) -> Value {
    loop {
        let chunk = body.data().await.unwrap().unwrap();
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        if let Some(event) = text.strip_prefix("data: ") {
            return serde_json::from_str(event.trim_end()).unwrap();
        }
    }
}

#[tokio::test]
async fn answers_match_request_id_and_generation() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "disk\n");
    let app = AppState::from_gcx(ws.gcx.clone()).await;
    let subscribe = "/v1/chats/chat-1/editor-link/subscribe";
    let roots = json!([ws.root, ws.root.join("missing")]);
    let offer = json!({"client": "Zed", "roots": roots, "read": true, "write": true});
    let missing = ws.root.join("missing");
    for roots in [json!([]), json!(["relative", ws.root]), json!([missing])] {
        let bad = respond(&app, subscribe, json!({"roots": roots})).await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "{roots}");
    }

    let response = respond(&app, subscribe, offer.clone()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body();
    let ready = event(&mut body).await;
    assert_eq!(ready["type"], "ready");
    let second = respond(&app, subscribe, offer).await;
    assert_eq!(second.status(), StatusCode::CONFLICT);
    let second = hyper::body::to_bytes(second.into_body()).await.unwrap();
    let second: Value = serde_json::from_slice(&second).unwrap();
    assert_eq!(second["code"], "editor_link_exists");

    let link = ws.gcx.editor_links.get("chat-1").unwrap();
    let path = link.locate(&file).unwrap();
    let read = tokio::spawn({
        let link = link.clone();
        async move { link.read_text(&path).await }
    });
    let asked = event(&mut body).await;
    assert_eq!(asked["type"], "request");
    assert_eq!(asked["op"], "read_text");
    assert_eq!(asked["path"], json!(file));

    let link_id = ready["link_id"].as_str().unwrap();
    let uri = format!("/v1/chats/chat-1/editor-link/{link_id}/answer");
    let good = json!({
        "token": ready["token"], "generation": ready["generation"], "id": asked["id"],
        "ok": {"text": "buffer\n"},
    });
    let with = |name: &str, value: Value| {
        let mut answer = good.clone();
        answer[name] = value;
        answer
    };
    let other = json!(Uuid::new_v4());
    for (uri, answer, expected) in [
        (&uri, with("generation", other.clone()), StatusCode::GONE),
        (&uri, with("id", json!("99")), StatusCode::GONE),
        (&uri, with("token", other), StatusCode::FORBIDDEN),
        (
            &uri,
            with("error", json!({"code": 1})),
            StatusCode::BAD_REQUEST,
        ),
        (
            &uri.replace("chat-1", "chat-2"),
            good.clone(),
            StatusCode::GONE,
        ),
        (&uri, good.clone(), StatusCode::OK),
        (&uri, good.clone(), StatusCode::GONE),
    ] {
        let status = respond(&app, uri, answer.clone()).await.status();
        assert_eq!(status, expected, "{uri} {answer}");
    }
    assert_eq!(read.await.unwrap().unwrap(), "buffer\n");

    drop(body);
    assert!(!link.is_open());
    let late = respond(&app, &uri, good).await;
    assert_eq!(late.status(), StatusCode::GONE);
}

#[tokio::test]
async fn text_beyond_the_limit_is_refused_and_ends_the_request() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "disk\n");
    let app = AppState::from_gcx(ws.gcx.clone()).await;
    let offer = json!({"roots": [ws.root], "read": true});
    let response = respond(&app, "/v1/chats/chat/editor-link/subscribe", offer).await;
    let mut body = response.into_body();
    let ready = event(&mut body).await;
    let link = ws.gcx.editor_links.get("chat").unwrap();
    let path = link.locate(&file).unwrap();
    let answer = |text: String, asked: &Value| {
        let link_id = ready["link_id"].as_str().unwrap();
        let uri = format!("/v1/chats/chat/editor-link/{link_id}/answer");
        let answer = json!({
            "token": ready["token"], "generation": ready["generation"], "id": asked["id"],
            "ok": {"text": text},
        });
        let app = app.clone();
        async move { respond(&app, &uri, answer).await.status() }
    };
    for (size, expected) in [
        (MAX_TEXT_BYTES, StatusCode::OK),
        (MAX_TEXT_BYTES + 1, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let read = link.read_text(&path);
        let serve = async {
            let asked = event(&mut body).await;
            answer("x".repeat(size), &asked).await
        };
        let (read, status) = tokio::join!(read, serve);
        assert_eq!(status, expected);
        assert_eq!(read.is_ok(), expected == StatusCode::OK);
    }
}

#[tokio::test]
async fn edit_whose_link_ends_before_it_is_sent_is_made_on_disk() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let chat = Chat::new(&ws.gcx).await;
    let mut stream = ws
        .gcx
        .editor_links
        .open(&chat.id, request(&ws.root))
        .unwrap();
    let edit = chat.edit(&file, "one", "two");
    let serve = async {
        loop {
            let Some(Frame::Request(id)) = stream.next().await else {
                panic!("the edit asks for the text first");
            };
            let is_write = |state: &State| {
                let event = state.waiting[&id].event.as_ref().unwrap();
                event.contains("write_text")
            };
            if is_write(&stream.link.state.lock()) {
                break;
            }
            stream.send(Frame::Request(id.clone())).unwrap();
            stream.link.answer(&id, Ok(Some("one\n".into())));
        }
        drop(stream);
    };
    let (result, ()) = tokio::join!(edit, serve);
    let result = result.unwrap();
    assert!(result.contains("1 | two"), "{result}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\n");
}

/// Commands, git and other agents write the file on disk. The editor notices that later, or not at
/// all while it holds unsaved text, so the file on disk may be newer than what the editor shows.
#[tokio::test]
async fn edit_keeps_a_newer_file_that_the_editor_has_not_loaded_yet() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root);
    // The file is open and unchanged.
    editor.types(&file, "one\ntwo\n");
    chat.cat(&file).await;
    editor.reloads(false);
    std::fs::write(&file, "one\ntwo\nfrom a command\n").unwrap();

    let edited = chat.edit(&file, "one", "1").await;
    let disk = std::fs::read_to_string(&file).unwrap();
    assert!(disk.contains("from a command"), "{disk:?} after {edited:?}");
}

#[tokio::test]
async fn cat_does_not_call_an_outdated_text_the_users_unsaved_changes() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root);
    editor.types(&file, "one\ntwo\n");
    chat.cat(&file).await;
    editor.reloads(false);
    std::fs::write(&file, "one\ntwo\nfrom a command\n").unwrap();

    let shown = chat.cat(&file).await;
    assert!(!shown.contains("has unsaved changes"), "{shown}");
}

#[tokio::test]
async fn edit_of_unsaved_text_keeps_a_newer_file_on_disk() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root);
    editor.types(&file, "one\ntwo\nunsaved\n");
    chat.cat(&file).await;
    std::fs::write(&file, "one\ntwo\nfrom a command\n").unwrap();

    let edited = chat.edit(&file, "one", "1").await;
    let disk = std::fs::read_to_string(&file).unwrap();
    assert!(disk.contains("from a command"), "{disk:?} after {edited:?}");
    assert!(editor.shows(&file).unwrap().contains("unsaved"));
}

/// The user deleted or renamed the file, so there is nothing left to save or to revert.
#[tokio::test]
async fn file_that_is_gone_from_disk_and_editor_blocks_no_write() {
    let ws = Workspace::new().await;
    let file = ws.file("src/a.rs", "one\n");
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root);
    editor.types(&file, "one\nunsaved\n");
    chat.cat(&file).await;
    std::fs::remove_file(&file).unwrap();
    editor.refuses_reads(Some(RESOURCE_NOT_FOUND));

    let directory = ws.root.join("src");
    refuse_known_unsaved(&file, false, None).await.unwrap();
    refuse_known_unsaved(&directory, true, None).await.unwrap();
}

#[tokio::test]
async fn deleted_file_blocks_writes_only_while_the_editor_has_text_to_lose() {
    let ws = Workspace::new().await;
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root);
    let deleted = |name: &str| {
        let file = ws.file(name, "one\n");
        let (chat, editor) = (&chat, &editor);
        async move {
            chat.cat(&file).await;
            editor.types(&file, "one\nunsaved\n");
            chat.cat(&file).await;
            std::fs::remove_file(&file).unwrap();
            let refused = refuse_known_unsaved(&file, false, None).await;
            assert!(refused.is_err(), "the user can still save it");
            file
        }
    };
    let closed = deleted("closed.rs").await;
    // Zed shows an empty text from here on.
    editor.closes(&closed);
    refuse_known_unsaved(&closed, false, None).await.unwrap();
    let reverted = deleted("reverted.rs").await;
    editor.reverts(&reverted);
    refuse_known_unsaved(&reverted, false, None).await.unwrap();
}

/// The editor still formats the text, and saves it when it is done.
#[tokio::test]
async fn answer_after_the_end_counts_for_a_write_on_its_way() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let app = AppState::from_gcx(ws.gcx.clone()).await;
    let offer = json!({"roots": [ws.root], "read": true, "write": true});
    let response = respond(&app, "/v1/chats/chat/editor-link/subscribe", offer).await;
    let mut body = response.into_body();
    let ready = event(&mut body).await;
    let link = ws.gcx.editor_links.get("chat").unwrap();
    let path = link.locate(&file).unwrap();
    let write = tokio::spawn({
        let link = link.clone();
        async move { link.write_text(&path, "two\n").await }
    });
    let asked = event(&mut body).await;
    assert_eq!(asked["op"], "write_text");
    drop(body);
    drop(link);
    assert!(matches!(write.await.unwrap(), Err(LinkError::Unknown(_))));

    let link_id = ready["link_id"].as_str().unwrap();
    let answer = |chat: &str, token: &Value, result: Value| {
        let uri = format!("/v1/chats/{chat}/editor-link/{link_id}/answer");
        let mut answer = result;
        answer["token"] = token.clone();
        answer["generation"] = ready["generation"].clone();
        answer["id"] = asked["id"].clone();
        let app = app.clone();
        async move { respond(&app, &uri, answer).await.status() }
    };
    let (token, done) = (&ready["token"], json!({"ok": {}}));
    let lost = json!({"error": {"code": -32603, "no_answer": true}});
    for (status, chat, token, result) in [
        (StatusCode::GONE, "other", token, &done),
        (StatusCode::FORBIDDEN, "chat", &json!("guess"), &done),
        (StatusCode::OK, "chat", token, &lost),
    ] {
        assert_eq!(answer(chat, token, result.clone()).await, status);
        let refused = refuse_known_unsaved(&file, false, None).await.unwrap_err();
        assert!(refused.contains("has not finished"), "{refused}");
    }
    assert_eq!(answer("chat", token, done.clone()).await, StatusCode::OK);
    refuse_known_unsaved(&file, false, None).await.unwrap();
    assert_eq!(answer("chat", token, done).await, StatusCode::GONE);
}

#[tokio::test]
async fn write_without_an_answer_blocks_its_file_for_a_limited_time() {
    let ws = Workspace::new().await;
    let file = ws.file("src/a.rs", "one\n");
    let directory = ws.root.join("src");
    let mut stream = ws.gcx.editor_links.open("chat", request(&ws.root)).unwrap();
    let path = linked(&stream, &file);
    let link = stream.link.clone();
    let mut write = Box::pin(link.write_text(&path, "two\n"));
    assert!(futures::poll!(&mut write).is_pending());
    let frame = stream.next().await.unwrap();
    stream.send(frame).unwrap();
    tokio::time::pause();
    drop(stream);
    assert!(matches!((&mut write).await, Err(LinkError::Unknown(_))));
    drop(write);
    drop(link);

    tokio::time::advance(LATE_WRITE - Duration::from_secs(1)).await;
    assert!(refuse_known_unsaved(&file, false, None).await.is_err());
    assert!(refuse_known_unsaved(&directory, true, None).await.is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    refuse_known_unsaved(&file, false, None).await.unwrap();
    refuse_known_unsaved(&directory, true, None).await.unwrap();
}

/// Hooks and approval come before the execution and do not run on behalf of the chat's editor.
#[tokio::test]
async fn only_an_executed_tool_call_reaches_the_editor() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&ws.gcx, &ws.root)
        .await;
    let app = AppState::from_gcx(ws.gcx.clone()).await;
    let editor = Editor::open(&ws.gcx, "chat", &ws.root);
    editor.types(&file, "one\nunsaved\n");
    let thread = ThreadParams {
        id: "chat".into(),
        model: "model".into(),
        admission_scope: Some(refact_chat_api::AdmissionScope::Project {
            root: ws.root.clone(),
        }),
        ..Default::default()
    };
    let call = |name: &str, args: Value| -> ChatToolCall {
        let function = json!({"name": name, "arguments": args.to_string()});
        serde_json::from_value(json!({"id": name, "type": "function", "function": function}))
            .unwrap()
    };
    let edit = call(
        "update_textdoc",
        json!({"path": file, "old_str": "one", "replacement": "two"}),
    );
    let (questions, denials, _) = check_tools_confirmation_reporting_auto(
        app.clone(),
        std::slice::from_ref(&edit),
        &[],
        &thread,
        None,
        "agent",
        Some("model"),
        &[],
        "",
        None,
        None,
    )
    .await;
    assert_eq!((questions.len(), denials.len()), (1, 0));
    assert_eq!(editor.asked(), []);

    let run = |call: ChatToolCall| {
        let (app, thread) = (app.clone(), &thread);
        async move {
            let options = ExecuteToolsOptions::default();
            let calls = [call];
            execute_tools(app, &calls, &[], thread, "agent", Some("model"), options)
                .await
                .0
        }
    };
    let shown = run(call("cat", json!({"paths": file}))).await;
    let shown = serde_json::to_string(&shown).unwrap();
    assert!(shown.contains("2 | unsaved"), "{shown}");
    let edited = run(edit).await;
    assert_eq!(edited[0].role, "diff", "{edited:?}");
    assert_eq!(editor.writes().len(), 1);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two\nunsaved\n");
}
