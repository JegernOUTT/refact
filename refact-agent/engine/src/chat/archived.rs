//! Which chats of a project an editor has archived. The flags are kept beside the chats: setting
//! one changes neither the chat's file nor its place in the list, and works for a chat that has
//! no file yet.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use axum::extract::{Path as RoutePath, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::alias::{lock_registry, read, write, ChatRegistry};
use super::trajectories;
use crate::app_state::AppState;
use crate::custom_error::ScratchError;

#[derive(Default, Serialize, Deserialize)]
struct Registry {
    #[serde(default)]
    archived: BTreeSet<String>,
}

impl ChatRegistry for Registry {
    const NAME: &'static str = "chat archive registry";
}

#[derive(Deserialize)]
pub struct ArchiveRequest {
    archived: bool,
}

fn registry_path(root: &Path) -> PathBuf {
    root.join(".refact").join("chat-archive.json")
}

pub(super) async fn archived_in(root: &Path) -> Result<BTreeSet<String>, String> {
    let registry: Registry = read(&registry_path(root)).await?;
    Ok(registry.archived)
}

/// True when the flag changed.
pub(super) async fn set(root: &Path, chat_id: &str, archived: bool) -> Result<bool, String> {
    static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _serialized = WRITER.lock().await;
    let path = registry_path(root);
    if !archived && !archived_in(root).await?.contains(chat_id) {
        return Ok(false);
    }
    let _locked = lock_registry::<Registry>(&path).await?;
    let mut registry: Registry = read(&path).await?;
    let changed = if archived {
        registry.archived.insert(chat_id.to_owned())
    } else {
        registry.archived.remove(chat_id)
    };
    if changed {
        write(&path, &registry).await?;
    }
    Ok(changed)
}

pub async fn handle_v1_trajectories_archive(
    State(app): State<AppState>,
    RoutePath(id): RoutePath<String>,
    Json(request): Json<ArchiveRequest>,
) -> Result<Json<Value>, ScratchError> {
    trajectories::validate_trajectory_id(&id)?;
    let archived = request.archived;
    let Some(root) = trajectories::project_of_chat(&app, &id).await else {
        return Err(ScratchError::new(
            StatusCode::NOT_FOUND,
            "Trajectory not found".into(),
        ));
    };
    let root = root.ok_or_else(|| {
        ScratchError::new(
            StatusCode::CONFLICT,
            "This chat belongs to no project, so it can't be archived".into(),
        )
    })?;
    let changed = set(&root, &id, archived)
        .await
        .map_err(|error| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    if changed {
        trajectories::announce_archived(&app, &id, archived).await;
    }
    Ok(Json(json!({"id": id, "archived": archived})))
}
