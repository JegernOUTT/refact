//! Dedicated public read paths. A grant is not a session or a project access key.
use std::path::Path;

use axum::http::StatusCode;
use refact_runtime_api::caller::MultiUserMode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::app_state::AppState;
use crate::http::multiuser::RequestIdentity;

mod app;
mod store;
#[cfg(test)]
mod tests;
mod transcript;

use store::Store;
pub(crate) use transcript::saved_message;
use transcript::{Message, Source};

type Result<T> = std::result::Result<T, StatusCode>;
const MISSING: StatusCode = StatusCode::NOT_FOUND;
const INVALID: StatusCode = StatusCode::BAD_REQUEST;
const UNSUPPORTED: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Snapshot,
    Live,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Target {
    Chat {
        id: String,
        #[serde(default)]
        mode: Mode,
    },
    Message {
        id: String,
        #[serde(rename = "chatId")]
        chat_id: String,
        #[serde(default)]
        mode: Mode,
    },
    App {
        id: Uuid,
    },
}

#[derive(Serialize)]
pub struct Issued {
    id: Uuid,
    code: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    id: Uuid,
    kind: &'static str,
    target_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<Mode>,
}

impl Link {
    fn new(id: Uuid, target: Target) -> Self {
        let (kind, target_id, chat_id, mode) = match target {
            Target::Chat {
                id,
                mode,
            } => ("chat", id, None, Some(mode)),
            Target::Message {
                id,
                chat_id,
                mode,
            } => ("message", id, Some(chat_id), Some(mode)),
            Target::App {
                id,
            } => ("app", id.to_string(), None, None),
        };
        Self {
            id,
            kind,
            target_id,
            chat_id,
            mode,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Material {
    Snapshot(Vec<Message>),
    Live(Source),
    App {
        revision: String,
        title: String,
        html: String,
    },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum View {
    Chat { mode: Mode, messages: Vec<Message> },
    Message { mode: Mode, messages: Vec<Message> },
    App { title: String, html: String },
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| UNAVAILABLE)?
}

fn project(identity: &RequestIdentity) -> Result<&Path> {
    if identity.mode != MultiUserMode::On || identity.project.is_none() {
        return Err(MISSING);
    }
    identity
        .root
        .as_deref()
        .filter(|root| root.is_absolute())
        .ok_or(MISSING)
}

async fn manager(identity: &RequestIdentity) -> Result<&Path> {
    let root = project(identity)?;
    if identity.actor().is_none() || !identity.revalidate().await {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(root)
}

pub async fn issue(app: &AppState, identity: &RequestIdentity, target: Target) -> Result<Issued> {
    let root = manager(identity).await?;
    let material = match &target {
        Target::App {
            id,
        } => app::published(root, *id).await?,
        Target::Chat {
            mode, ..
        }
        | Target::Message {
            mode, ..
        } => {
            let (source, messages) = transcript::read(app, root, &target, None).await?;
            match mode {
                Mode::Snapshot => Material::Snapshot(messages),
                Mode::Live => Material::Live(source),
            }
        }
    };
    let store = Store::for_project(app, identity, root).await?;
    manager(identity).await?;
    blocking(move || store.issue(target, material)).await
}

pub async fn list(app: &AppState, identity: &RequestIdentity) -> Result<Vec<Link>> {
    let store = Store::for_project(app, identity, manager(identity).await?).await?;
    blocking(move || store.list()).await
}

pub async fn revoke(app: &AppState, identity: &RequestIdentity, id: Uuid) -> Result<()> {
    let store = Store::for_project(app, identity, manager(identity).await?).await?;
    blocking(move || store.revoke(id)).await
}

pub async fn view(app: &AppState, identity: &RequestIdentity, code: String) -> Result<View> {
    if code.len() != 64
        || !code
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(MISSING);
    }
    let root = project(identity)?;
    let store = Store::for_project(app, identity, root).await?;
    let (record, target, material) = blocking(move || store.lookup(&code)).await?;
    let view = match (&target, material) {
        (
            Target::App {
                ..
            },
            Material::App {
                title,
                html,
                ..
            },
        ) => View::App {
            title,
            html,
        },
        (
            Target::Chat {
                mode, ..
            }
            | Target::Message {
                mode, ..
            },
            material,
        ) => {
            let messages = match (mode, material) {
                (Mode::Snapshot, Material::Snapshot(messages)) => messages,
                (Mode::Live, Material::Live(source)) => {
                    transcript::read(app, root, &target, Some(&source))
                        .await
                        .map_err(|_| MISSING)?
                        .1
                }
                _ => return Err(MISSING),
            };
            if matches!(target, Target::Message { .. }) {
                if messages.len() != 1 {
                    return Err(MISSING);
                }
                View::Message {
                    mode: *mode,
                    messages,
                }
            } else {
                View::Chat {
                    mode: *mode,
                    messages,
                }
            }
        }
        _ => return Err(MISSING),
    };
    // Recheck after projection, including waits on a live session. No long-lived stream is issued.
    let store = Store::for_project(app, identity, root).await?;
    blocking(move || store.recheck(record)).await?;
    Ok(view)
}
