//! Lets the chat's file tools read and write the client's open buffers.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::task::AbortOnDropHandle;

use crate::backend::{BackendError, EngineCall};
use crate::client::{Client, FileError};
use crate::engine::Engine;
use crate::ids::SessionId;

/// After a stream that worked, and after a refusal, such as when another editor serves the chat.
const RETRY_SOON: Duration = Duration::from_secs(1);
const RETRY_LATER: Duration = Duration::from_secs(15);

const INVALID_PARAMS: i64 = -32602;
const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL_ERROR: i64 = -32603;

/// Serves the engine's file requests for one chat until dropped. Does nothing for a client without
/// file methods, or when another editor already serves the chat.
#[derive(Debug)]
pub struct EditorLink {
    _serving: Option<AbortOnDropHandle<()>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    Ready {
        link_id: String,
        generation: Value,
        token: String,
    },
    Request {
        id: String,
        #[serde(flatten)]
        operation: Operation,
    },
    Cancel {
        id: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Operation {
    op: String,
    path: PathBuf,
    text: Option<String>,
}

/// Identifies the stream whose requests are answered.
#[derive(Clone)]
struct Link {
    id: String,
    generation: Value,
    token: String,
}

struct Server {
    engine: Engine,
    session: SessionId,
    client: Arc<dyn Client>,
    roots: Vec<PathBuf>,
}

impl EditorLink {
    pub fn open(
        engine: Engine,
        session: SessionId,
        client: Arc<dyn Client>,
        roots: Vec<PathBuf>,
    ) -> Self {
        let features = client.features();
        if !features.read_files && !features.write_files {
            return Self {
                _serving: None,
            };
        }
        let server = Arc::new(Server {
            engine,
            session,
            client,
            roots,
        });
        Self {
            _serving: Some(AbortOnDropHandle::new(tokio::spawn(server.run()))),
        }
    }
}

impl Server {
    async fn run(self: Arc<Self>) {
        loop {
            let features = self.client.features();
            let call = EngineCall::post(
                format!("/chats/{}/editor-link/subscribe", self.session.chat_id()),
                json!({
                    "client": features.client_name,
                    "roots": self.roots,
                    "read": features.read_files,
                    "write": features.write_files,
                }),
            );
            let backend = self.engine.backend();
            let served = match backend.open_stream(self.engine.project_id(), call).await {
                Ok(events) => self.clone().serve(events).await,
                Err(error @ BackendError::Incompatible(_)) => {
                    tracing::warn!(session = %self.session, %error, "open buffers are not used");
                    return;
                }
                Err(error) => {
                    tracing::debug!(session = %self.session, %error, "the editor link is not open");
                    false
                }
            };
            let pause = if served { RETRY_SOON } else { RETRY_LATER };
            tokio::time::sleep(pause).await;
        }
    }

    /// Answers requests until the stream ends. Whether it had been ready.
    async fn serve(
        self: Arc<Self>,
        mut events: futures::stream::BoxStream<'static, Result<Value, BackendError>>,
    ) -> bool {
        let mut link: Option<Link> = None;
        // The engine takes a read back when it no longer waits for it. A write cannot be taken
        // back, so it always runs to its end and is always answered.
        let mut reads: HashMap<String, AbortOnDropHandle<()>> = HashMap::new();
        while let Some(event) = events.next().await {
            let event = match event.map(|event| Event::deserialize(&event)) {
                Ok(Ok(event)) => event,
                // Its text stays out of the log, for it may quote a file.
                Ok(Err(_)) => {
                    tracing::warn!(session = %self.session, "unreadable editor link event");
                    continue;
                }
                Err(error) => {
                    tracing::debug!(session = %self.session, %error, "the editor link dropped");
                    break;
                }
            };
            match event {
                Event::Ready {
                    link_id,
                    generation,
                    token,
                } => {
                    link = Some(Link {
                        id: link_id,
                        generation,
                        token,
                    });
                }
                Event::Request {
                    id,
                    operation,
                } => {
                    let Some(link) = link.clone() else {
                        tracing::warn!(session = %self.session, "a file request came before the editor link was ready");
                        continue;
                    };
                    let is_read = operation.op == "read_text";
                    let task = tokio::spawn(self.clone().answer(link, id.clone(), operation));
                    reads.retain(|_, read| !read.is_finished());
                    if is_read {
                        reads.insert(id, AbortOnDropHandle::new(task));
                    }
                }
                Event::Cancel {
                    id,
                } => {
                    reads.remove(&id);
                }
                Event::Unknown => {}
            }
        }
        link.is_some()
    }

    async fn answer(self: Arc<Self>, link: Link, id: String, operation: Operation) {
        let mut answer = match self.perform(operation).await {
            Ok(result) => json!({"ok": result}),
            Err(FileError::Rejected {
                code,
                message,
            }) => json!({"error": {"code": code, "message": message}}),
            // The engine must not take this for a refusal: a write may have happened.
            Err(error @ FileError::NoAnswer) => json!({"error": {
                "code": INTERNAL_ERROR, "message": error.to_string(), "no_answer": true,
            }}),
        };
        answer["token"] = json!(link.token);
        answer["generation"] = link.generation;
        answer["id"] = json!(id);
        let path = format!(
            "/chats/{}/editor-link/{}/answer",
            self.session.chat_id(),
            link.id
        );
        match self.engine.call(EngineCall::post(path, answer)).await {
            Ok(reply) if reply.is_success() || reply.status == 410 => {}
            Ok(reply) => {
                tracing::warn!(session = %self.session, status = reply.status, "the engine refused an answer about a file");
            }
            Err(error) => {
                tracing::warn!(session = %self.session, %error, "an answer about a file was lost");
            }
        }
    }

    async fn perform(&self, operation: Operation) -> Result<Value, FileError> {
        let refuse = |code, message: &str| {
            Err(FileError::Rejected {
                code,
                message: message.into(),
            })
        };
        let Operation {
            op,
            path,
            text,
        } = operation;
        if !self.may_touch(&path) {
            return refuse(
                INVALID_PARAMS,
                "the file is outside of the session's directories",
            );
        }
        let features = self.client.features();
        match (op.as_str(), text) {
            ("read_text", _) if features.read_files => {
                let text = self.client.read_text_file(&self.session, &path).await?;
                Ok(json!({"text": text}))
            }
            ("write_text", Some(text)) if features.write_files => {
                self.client
                    .write_text_file(&self.session, &path, &text)
                    .await?;
                Ok(json!({}))
            }
            ("write_text", None) => refuse(INVALID_PARAMS, "there is no text to write"),
            _ => refuse(METHOD_NOT_FOUND, "the editor does not support this"),
        }
    }

    fn may_touch(&self, path: &Path) -> bool {
        path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            && self.roots.iter().any(|root| path.starts_with(root))
    }
}

#[cfg(test)]
mod tests;
