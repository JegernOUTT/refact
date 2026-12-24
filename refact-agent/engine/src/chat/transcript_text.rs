//! What the user and the agent said in a saved chat, for editors that search in their chats. Read
//! from its file: the chat is not loaded, and nothing changes.

use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::trajectories;
use super::unused::answer;
use crate::custom_error::ScratchError;
use crate::event_bus_core::public_links::saved_message;
use crate::global_context::GlobalContext;

/// Another one whenever the same file gives other messages.
const PROJECTION: u8 = 1;
const MAX_FILE: u64 = 64 << 20;
/// In bytes of JSON.
const MAX_MESSAGES: usize = 4 << 20;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Part {
    /// Only which state of the chat it is. Editors ask this for every chat they know.
    Revision,
    Text,
}

#[derive(Serialize)]
struct Transcript {
    revision: String,
    #[serde(flatten)]
    said: Option<Said>,
}

#[derive(Default, Serialize)]
struct Said {
    messages: Vec<Value>,
    /// Something is missing from the messages.
    truncated: bool,
}

enum Failure {
    /// There is no such chat, or nobody can read it.
    Missing,
    Changed,
    Io(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::Missing,
            _ => Self::Io(error),
        }
    }
}

pub(super) async fn get(
    gcx: Arc<GlobalContext>,
    id: String,
    part: Part,
) -> Result<Response<Body>, ScratchError> {
    let failed = |error: String| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, error);
    let transcript = match trajectories::saved_file(gcx, &id).await {
        Some(file) => tokio::task::spawn_blocking(move || read(&file, &id, part))
            .await
            .map_err(|error| failed(error.to_string()))?,
        None => Err(Failure::Missing),
    };
    match transcript {
        Ok(transcript) => Ok(answer(StatusCode::OK, json!(transcript))),
        Err(Failure::Missing) => Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            "Trajectory not found".into(),
        )),
        Err(Failure::Changed) => Ok(answer(
            StatusCode::CONFLICT,
            json!({"code": "transcript_changed", "error": "The chat changed while it was read."}),
        )),
        Err(Failure::Io(error)) => Err(failed(format!("The chat cannot be read: {error}"))),
    }
}

fn read(path: &Path, id: &str, part: Part) -> Result<Transcript, Failure> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    let revision = revision(path, &metadata);
    let said = match part {
        Part::Revision => None,
        Part::Text if metadata.len() > MAX_FILE => Some(Said {
            truncated: true,
            ..Said::default()
        }),
        Part::Text => {
            let chat = whole(file, path, &revision)?;
            Some(said(&chat, id).ok_or(Failure::Missing)?)
        }
    };
    Ok(Transcript {
        revision,
        said,
    })
}

/// From metadata alone, because it is asked for so often.
fn revision(path: &Path, metadata: &Metadata) -> String {
    let saved = metadata.modified().ok();
    let saved = saved.and_then(|at| at.duration_since(UNIX_EPOCH).ok());
    #[cfg(unix)]
    let file = std::os::unix::fs::MetadataExt::ino(metadata);
    #[cfg(not(unix))]
    let file = 0;
    let state = (PROJECTION, path, metadata.len(), saved, file);
    hex::encode(&Sha256::digest(format!("{state:?}"))[..16])
}

/// What an opened file holds, unless there is another one in its place now.
fn whole(file: File, path: &Path, opened: &str) -> Result<Vec<u8>, Failure> {
    let mut content = Vec::new();
    file.take(MAX_FILE).read_to_end(&mut content)?;
    match fs::metadata(path) {
        Ok(metadata) if revision(path, &metadata) == opened => Ok(content),
        _ => Err(Failure::Changed),
    }
}

fn said(chat: &[u8], id: &str) -> Option<Said> {
    #[derive(Deserialize)]
    struct Chat<'a> {
        id: String,
        #[serde(borrow)]
        messages: Vec<&'a RawValue>,
    }
    let chat: Chat = serde_json::from_slice(chat).ok()?;
    if chat.id != id {
        return None;
    }
    let mut said = Said::default();
    let mut size = 2;
    for row in chat.messages {
        let message = match saved_message(row) {
            Ok(Some(message)) if !answers_questions(&message.text) => message,
            Ok(_) => continue,
            Err(_) => {
                said.truncated = true;
                continue;
            }
        };
        let message = json!({"role": message.role, "text": message.text});
        size += message.to_string().len() + 1;
        if size > MAX_MESSAGES {
            said.truncated = true;
            break;
        }
        said.messages.push(message);
    }
    Some(said)
}

/// Such a message belongs to the call that asked.
fn answers_questions(text: &str) -> bool {
    text.starts_with('{')
        && serde_json::from_str::<Value>(text)
            .is_ok_and(|answer| answer["type"] == "ask_questions_answer")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use hyper::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::app_state::AppState;

    struct Project {
        app: AppState,
        root: tempfile::TempDir,
    }

    impl Project {
        async fn new() -> Self {
            let root = crate::test_paths::tempdir();
            let gcx = crate::global_context::tests::make_test_gcx().await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().into()];
            Self {
                app: AppState::from_gcx(gcx).await,
                root,
            }
        }

        /// A saved chat in the folder of another, or in its own.
        fn save(&self, folder: &str, id: &str, messages: Value) -> PathBuf {
            let folder = self.root.path().join(".refact/trajectories").join(folder);
            let file = folder.join(format!("{id}.json"));
            std::fs::create_dir_all(folder).unwrap();
            let chat = json!({"id": id, "title": "Title", "model": "m", "mode": "agent",
                "tool_use": "agent", "messages": messages, "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"});
            std::fs::write(&file, chat.to_string()).unwrap();
            file
        }

        async fn get(&self, id: &str, part: &str) -> (StatusCode, Value) {
            let path = format!("/v1/trajectories/{id}?transcript={part}");
            let request = Request::get(path).body(Body::empty()).unwrap();
            let router = crate::http::routers::make_refact_http_server(self.app.clone());
            let answer = router.oneshot(request).await.unwrap();
            let status = answer.status();
            let body = hyper::body::to_bytes(answer.into_body()).await.unwrap();
            (status, serde_json::from_slice(&body).unwrap_or_default())
        }

        async fn read(&self, id: &str, part: &str) -> Value {
            let (status, answer) = self.get(id, part).await;
            assert_eq!(status, StatusCode::OK, "{id}: {answer}");
            answer
        }
    }

    fn said(role: &str, text: &str) -> Value {
        json!({"role": role, "text": text})
    }

    #[tokio::test]
    async fn only_what_the_user_and_the_agent_said_is_told() {
        let project = Project::new().await;
        let delivered = json!({"id": "d1", "source": "agents.mail", "push": "append", "at_ms": 1});
        let answered = json!({"type": "ask_questions_answer", "tool_call_id": "q", "answers": []});
        let messages = json!([
            {"role": "system", "content": "SECRET system prompt"},
            {"role": "user", "content": "Look at @file /p/a.py"},
            {"role": "context_file", "content": [{"file_name": "/p/a.py",
                "file_content": "SECRET contents", "line1": 1, "line2": 1}]},
            {"role": "plain_text", "content": "SECRET page"},
            {"role": "assistant", "content": "I will.", "reasoning_content": "SECRET thought",
                "thinking_blocks": [{"type": "thinking", "thinking": "SECRET thought"}],
                "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "shell", "arguments": "{\"command\":\"SECRET\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "SECRET output"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "c2", "type": "function",
                "function": {"name": "cat", "arguments": "{}"}}]},
            {"role": "user", "content": [
                {"m_type": "text", "m_content": "See this"},
                {"m_type": "image/png", "m_content": "SECRET"},
                {"m_type": "attachment", "m_content": "{\"name\":\"SECRET.pdf\"}"}]},
            {"role": "user", "content": "SECRET mail of an agent", "delivery": delivered},
            {"role": "user", "content": answered.to_string()},
            {"role": "event", "content": "SECRET report", "event": {"subkind": "system_notice",
                "source": "agents.spawn", "payload": {"agent_id": "a"}}},
            {"role": "assistant", "content": "SECRET draft", "_ui_only": true},
            {"role": "assistant", "content": "SECRET summary",
                "compression": {"kind": "llm_segment_summary"}},
            {"role": "compression_report", "content": "SECRET report", "compression_report": {}},
            {"role": "error", "content": "SECRET failure"},
            {"role": "cd_instruction", "content": "SECRET note"},
            {"role": "assistant", "content": "Done: {\"type\": 42}"},
        ]);
        project.save("said", "said", messages);
        let answer = project.read("said", "text").await;
        let expected = json!([
            said("user", "Look at @file /p/a.py"),
            said("assistant", "I will."),
            said("user", "See this"),
            said("assistant", "Done: {\"type\": 42}"),
        ]);
        assert_eq!(answer["messages"], expected);
        assert_eq!(answer["truncated"], false);
    }

    #[tokio::test]
    async fn the_revision_is_that_of_the_file_and_nothing_is_loaded() {
        let project = Project::new().await;
        let one = json!([{"role": "user", "content": "One"}]);
        let file = project.save("a", "a", one.clone());
        // A copy of a chat lies in the folder of the first one.
        project.save("a", "copy", one.clone());
        let records = |root: &Path| {
            let entries = walkdir::WalkDir::new(root).sort_by_file_name().into_iter();
            let entries = entries.map(|entry| entry.unwrap());
            let entry = |entry: walkdir::DirEntry| {
                let modified = entry.metadata().unwrap().modified().unwrap();
                (entry.path().to_owned(), modified)
            };
            entries.map(entry).collect::<Vec<_>>()
        };
        let before = records(project.root.path());
        for id in ["a", "copy"] {
            let revision = project.read(id, "revision").await;
            assert_eq!(revision.as_object().unwrap().len(), 1, "{revision}");
            assert_eq!(project.read(id, "revision").await, revision);
            let text = project.read(id, "text").await;
            assert_eq!(text["revision"], revision["revision"]);
            assert_eq!(text["messages"], json!([said("user", "One")]));
        }
        assert_eq!(records(project.root.path()), before);
        assert!(project.app.chat.sessions.read().await.is_empty());

        let old = project.read("a", "revision").await;
        std::fs::remove_file(file).unwrap();
        project.save("a", "a", json!([{"role": "user", "content": "Two"}]));
        let new = project.read("a", "text").await;
        assert_ne!(new["revision"], old["revision"]);
        assert_eq!(new["messages"], json!([said("user", "Two")]));

        for part in ["revision", "text"] {
            let (status, _) = project.get("nobody", part).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{part}");
        }
        let (status, _) = project.get("a", "all").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_chat_that_is_too_long_is_cut_between_messages() {
        let project = Project::new().await;
        let long = "x".repeat(3 << 20);
        let messages = json!([{"role": "user", "content": "First"},
            {"role": "assistant", "content": long}, {"role": "user", "content": long},
            {"role": "assistant", "content": "Last"}]);
        project.save("long", "long", messages);
        let answer = project.read("long", "text").await;
        assert_eq!(answer["truncated"], true);
        let told = answer["messages"].as_array().unwrap();
        assert_eq!(told.len(), 2);
        assert_eq!(told[1], said("assistant", &long));

        let file = project.save("huge", "huge", json!([{"role": "user", "content": "Hi"}]));
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_len((64 << 20) + 1).unwrap();
        let answer = project.read("huge", "text").await;
        assert_eq!(
            (&answer["messages"], &answer["truncated"]),
            (&json!([]), &json!(true))
        );
        let revision = project.read("huge", "revision").await;
        assert_eq!(answer["revision"], revision["revision"]);
    }

    #[test]
    fn a_change_during_the_read_is_told() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.json");
        let open = || {
            std::fs::write(&path, "old").unwrap();
            let file = File::open(&path).unwrap();
            let opened = revision(&path, &file.metadata().unwrap());
            (file, opened)
        };
        let (file, opened) = open();
        assert_eq!(whole(file, &path, &opened).ok().unwrap(), b"old");

        let (file, opened) = open();
        let new = folder.path().join("new");
        std::fs::write(&new, "new").unwrap();
        std::fs::rename(new, &path).unwrap();
        assert!(matches!(whole(file, &path, &opened), Err(Failure::Changed)));

        let (file, opened) = open();
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(whole(file, &path, &opened), Err(Failure::Changed)));
    }

    /// Lists leave out a chat whose file nobody can read.
    #[tokio::test]
    async fn a_broken_file_is_no_chat() {
        let project = Project::new().await;
        for (id, content) in [
            ("cut", "{\"id\": \"cut\", \"mess"),
            ("other", "{\"id\": \"b\"}"),
        ] {
            std::fs::write(project.save(id, id, json!([])), content).unwrap();
            let (status, answer) = project.get(id, "text").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {answer}");
        }
    }
}
