use std::sync::Mutex;

use async_trait::async_trait;
use futures::channel::mpsc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::super::bounded::{run, run_paused};
use super::*;
use crate::backend::Method;
use crate::client::{Form, FormReply, PermissionReply, PermissionRequest};
use crate::features::Features;
use crate::testing::{reply, FakeBackend, PROJECT};
use crate::update::{Task, Update};

const SUBSCRIBE: &str = "/chats/chat/editor-link/subscribe";
const ANSWER: &str = "/chats/chat/editor-link/*/answer";

/// An absolute path, which needs a drive on Windows.
#[cfg(windows)]
macro_rules! at {
    ($path:literal) => {
        concat!("C:", $path)
    };
}
#[cfg(not(windows))]
macro_rules! at {
    ($path:literal) => {
        $path
    };
}

type Events = mpsc::UnboundedSender<Result<Value, BackendError>>;

/// An editor whose files are all open and that answers once `go` lets it.
struct Editor {
    features: Features,
    outcome: Result<String, FileError>,
    asked: Mutex<Vec<String>>,
    go: CancellationToken,
    /// Tells when a request was given up.
    given_up: Notify,
}

struct GivenUp<'a>(&'a Notify, bool);

impl Drop for GivenUp<'_> {
    fn drop(&mut self) {
        if !self.1 {
            self.0.notify_one();
        }
    }
}

impl Editor {
    async fn act(&self, what: String) -> Result<String, FileError> {
        self.asked.lock().unwrap().push(what);
        let mut guard = GivenUp(&self.given_up, false);
        self.go.cancelled().await;
        guard.1 = true;
        self.outcome.clone()
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl Client for Editor {
    fn features(&self) -> &Features {
        &self.features
    }

    fn update(&self, _session: &SessionId, _update: Update) {}

    fn has_child(&self, _child: &SessionId) -> bool {
        false
    }

    fn open_tasks(&self, _session: &SessionId) -> Vec<Task> {
        Vec::new()
    }

    async fn ask_permission(
        &self,
        _request: PermissionRequest,
        _withdrawn: CancellationToken,
    ) -> PermissionReply {
        PermissionReply::Dismissed
    }

    async fn ask(&self, _form: Form, _withdrawn: CancellationToken) -> FormReply {
        FormReply::Dismissed
    }

    async fn read_text_file(&self, session: &SessionId, path: &Path) -> Result<String, FileError> {
        self.act(format!("read {} {}", session.chat_id(), path.display()))
            .await
    }

    async fn write_text_file(
        &self,
        session: &SessionId,
        path: &Path,
        text: &str,
    ) -> Result<(), FileError> {
        self.act(format!(
            "write {} {} {text}",
            session.chat_id(),
            path.display()
        ))
        .await
        .map(drop)
    }
}

fn editor(outcome: Result<&str, FileError>) -> Editor {
    let editor = Editor {
        features: Features {
            client_name: "Zed".into(),
            read_files: true,
            write_files: true,
            ..Features::default()
        },
        outcome: outcome.map(str::to_owned),
        asked: Mutex::default(),
        go: CancellationToken::new(),
        given_up: Notify::new(),
    };
    editor.go.cancel();
    editor
}

fn busy_editor() -> Editor {
    Editor {
        go: CancellationToken::new(),
        ..editor(Ok("text"))
    }
}

/// Streams that the test writes to, in the order in which they are opened.
fn streams(backend: &FakeBackend, count: usize) -> Vec<Events> {
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..count).map(|_| mpsc::unbounded()).unzip();
    let receivers = Mutex::new(receivers.into_iter());
    backend.route_stream(Method::Post, SUBSCRIBE, move |_| {
        let next = receivers.lock().unwrap().next();
        next.map(|events| events.boxed())
            .ok_or_else(|| BackendError::Unavailable("another editor serves the chat".into()))
    });
    backend.route(Method::Post, ANSWER, |_| reply(200, Value::Null));
    senders
}

fn open(backend: &Arc<FakeBackend>, editor: &Arc<Editor>) -> EditorLink {
    EditorLink::open(
        Engine::new(backend.clone(), PROJECT),
        SessionId::new("chat", PROJECT).unwrap(),
        editor.clone(),
        vec![at!("/work/demo").into(), at!("/work/lib").into()],
    )
}

fn send(events: &Events, event: Value) {
    events.unbounded_send(Ok(event)).unwrap();
}

fn ready(events: &Events, link: &str) {
    send(
        events,
        json!({"type": "ready", "link_id": link, "generation": format!("{link}-generation"), "token": format!("{link}-token")}),
    );
}

fn request(events: &Events, id: &str, op: &str, path: &str) {
    let mut event = json!({"type": "request", "id": id, "op": op, "path": path});
    if op == "write_text" {
        event["text"] = json!("new\r\ntext");
    }
    send(events, event);
}

async fn answered(backend: &FakeBackend, index: usize) -> (String, Value) {
    let call = backend.wait_for_call(Method::Post, ANSWER, index).await;
    (call.path, call.body.unwrap())
}

async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn files_are_read_and_written_through_the_editor() {
    run(async {
        let backend = FakeBackend::new(at!("/work/demo"));
        let events = streams(&backend, 1).remove(0);
        let editor = Arc::new(editor(Ok("old\r\ntext")));
        let link = open(&backend, &editor);
        let subscription = backend.wait_for_call(Method::Post, SUBSCRIBE, 0).await;
        assert_eq!(
            subscription.body,
            Some(
                json!({"client": "Zed", "roots": [at!("/work/demo"), at!("/work/lib")], "read": true, "write": true})
            )
        );

        ready(&events, "l1");
        request(&events, "1", "read_text", at!("/work/demo/a.rs"));
        let (path, answer) = answered(&backend, 0).await;
        assert_eq!(path, "/chats/chat/editor-link/l1/answer");
        assert_eq!(
            answer,
            json!({"ok": {"text": "old\r\ntext"}, "token": "l1-token", "generation": "l1-generation", "id": "1"})
        );
        request(&events, "2", "write_text", at!("/work/lib/b.rs"));
        let (_, answer) = answered(&backend, 1).await;
        assert_eq!((&answer["id"], &answer["ok"]), (&json!("2"), &json!({})));
        assert_eq!(
            editor.asked(),
            [
                concat!("read chat ", at!("/work/demo/a.rs")),
                concat!("write chat ", at!("/work/lib/b.rs"), " new\r\ntext")
            ]
        );
        assert!(!format!("{link:?}").contains("token"));
    });
}

#[test]
fn requests_the_editor_must_not_see_are_refused() {
    run(async {
        let backend = FakeBackend::new(at!("/work/demo"));
        let events = streams(&backend, 1).remove(0);
        let mut reader = editor(Ok("text"));
        reader.features.write_files = false;
        let editor = Arc::new(reader);
        let _link = open(&backend, &editor);
        ready(&events, "l1");
        for (index, (op, path)) in [
            ("read_text", "/etc/passwd"),
            ("read_text", at!("/work/demo-2/a.rs")),
            ("read_text", at!("/work/demo/../secret")),
            ("read_text", "a.rs"),
            ("write_text", at!("/work/demo/a.rs")),
            ("delete", at!("/work/demo/a.rs")),
        ]
        .into_iter()
        .enumerate()
        {
            request(&events, &index.to_string(), op, path);
            let (_, answer) = answered(&backend, index).await;
            assert_eq!(answer["id"], index.to_string());
            assert!(answer["error"]["code"].is_i64(), "{op} {path}: {answer}");
            assert!(answer["error"].get("no_answer").is_none());
        }
        assert!(editor.asked().is_empty());
    });
}

#[test]
fn a_missing_answer_differs_from_a_refusal() {
    run(async {
        let refused = FileError::Rejected {
            code: -32002,
            message: "the file is read-only".into(),
        };
        for (outcome, error) in [
            (
                refused,
                json!({"code": -32002, "message": "the file is read-only"}),
            ),
            (
                FileError::NoAnswer,
                json!({"code": -32603, "message": "the editor did not answer", "no_answer": true}),
            ),
        ] {
            let backend = FakeBackend::new(at!("/work/demo"));
            let events = streams(&backend, 1).remove(0);
            let _link = open(&backend, &Arc::new(editor(Err(outcome))));
            ready(&events, "l1");
            request(&events, "1", "write_text", at!("/work/demo/a.rs"));
            let (_, answer) = answered(&backend, 0).await;
            assert_eq!(answer["error"], error);
            assert!(answer.get("ok").is_none());
        }
    });
}

#[test]
fn a_cancelled_read_is_given_up_and_a_write_is_finished() {
    run(async {
        let backend = FakeBackend::new(at!("/work/demo"));
        let events = streams(&backend, 1).remove(0);
        let editor = Arc::new(busy_editor());
        let _link = open(&backend, &editor);
        ready(&events, "l1");
        request(&events, "1", "read_text", at!("/work/demo/a.rs"));
        request(&events, "2", "write_text", at!("/work/demo/b.rs"));
        settle().await;
        assert_eq!(editor.asked().len(), 2);
        for id in ["1", "2", "unknown"] {
            send(&events, json!({"type": "cancel", "id": id}));
        }
        editor.given_up.notified().await;
        editor.go.cancel();
        let (_, answer) = answered(&backend, 0).await;
        assert_eq!(answer["id"], "2");
        settle().await;
        assert_eq!(backend.calls_to(Method::Post, ANSWER).len(), 1);
    });
}

#[test]
fn the_stream_is_opened_again_after_it_dropped() {
    run_paused(async {
        let backend = FakeBackend::new(at!("/work/demo"));
        let mut open_streams = streams(&backend, 2);
        let (second, first) = (open_streams.remove(1), open_streams.remove(0));
        let editor = Arc::new(busy_editor());
        let link = open(&backend, &editor);
        ready(&first, "l1");
        request(&first, "1", "read_text", at!("/work/demo/a.rs"));
        request(&first, "1w", "write_text", at!("/work/demo/a.rs"));
        settle().await;
        assert_eq!(editor.asked().len(), 2);
        first
            .unbounded_send(Err(BackendError::Unavailable("reset".into())))
            .unwrap();
        // Nobody waits for the read any more. The write belongs to the old link.
        editor.given_up.notified().await;
        backend.wait_for_call(Method::Post, SUBSCRIBE, 1).await;
        editor.go.cancel();
        let (path, answer) = answered(&backend, 0).await;
        assert_eq!(
            (path.as_str(), &answer["id"]),
            ("/chats/chat/editor-link/l1/answer", &json!("1w"))
        );

        send(&second, json!({"type": "from the future"}));
        send(&second, json!({"type": "request"}));
        ready(&second, "l2");
        request(&second, "1", "read_text", at!("/work/demo/a.rs"));
        let (path, answer) = answered(&backend, 1).await;
        assert_eq!(path, "/chats/chat/editor-link/l2/answer");
        assert_eq!(answer["token"], "l2-token");

        drop(link);
        settle().await;
        assert!(second.is_closed());
    });
}

#[test]
fn a_chat_served_by_another_editor_is_left_alone_for_a_while() {
    run_paused(async {
        let backend = FakeBackend::new(at!("/work/demo"));
        streams(&backend, 0);
        let _link = open(&backend, &Arc::new(editor(Ok("text"))));
        let attempts = || backend.calls_to(Method::Post, SUBSCRIBE).len();
        tokio::time::sleep(RETRY_LATER - Duration::from_millis(1)).await;
        assert_eq!(attempts(), 1);
        tokio::time::sleep(Duration::from_millis(2)).await;
        assert_eq!(attempts(), 2);

        // An engine without the route will not get one.
        backend.route_stream(Method::Post, SUBSCRIBE, |_| {
            Err(BackendError::Incompatible("too old".into()))
        });
        tokio::time::sleep(RETRY_LATER * 5).await;
        assert_eq!(attempts(), 3);
    });
}

#[test]
fn a_client_without_file_methods_opens_no_link() {
    run_paused(async {
        let backend = FakeBackend::new(at!("/work/demo"));
        streams(&backend, 1);
        let mut plain = editor(Ok("text"));
        plain.features.read_files = false;
        plain.features.write_files = false;
        let _link = open(&backend, &Arc::new(plain));
        tokio::time::sleep(RETRY_LATER * 2).await;
        assert!(backend.calls().is_empty());
    });
}
