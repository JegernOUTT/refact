//! Settings files shared by the HTTP settings handlers (refact-server), the web-search settings and
//! Buddy: atomic writes and the persisted trajectory runtime settings.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use hyper::StatusCode;
use tokio::io::AsyncWriteExt;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;

fn server_error(message: impl Into<String>) -> ScratchError {
    ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, message.into())
}

/// Writes `content` to `path` through a fresh `0600` temporary file, synced and renamed into place.
pub async fn atomic_write(path: &Path, content: &str) -> Result<(), ScratchError> {
    let parent = path
        .parent()
        .ok_or_else(|| server_error(format!("{} has no parent directory", path.display())))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| server_error(format!("cannot create {}: {}", parent.display(), e)))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("settings.yaml");
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        file_name,
        std::process::id(),
        nonce
    ));
    let result = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp).await?;
        file.write_all(content.as_bytes()).await?;
        file.flush().await?;
        file.sync_all().await?;
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(server_error(format!(
            "cannot atomically write {}: {}",
            path.display(),
            error
        )));
    }
    Ok(())
}

pub fn buddy_trajectory_parse(
    bytes: &[u8],
) -> Result<crate::runtime_settings::TrajectoryRuntimeSettings, String> {
    crate::runtime_settings::parse_persisted(bytes)
}

pub async fn buddy_trajectory_snapshot(app: &AppState) -> Result<Option<Vec<u8>>, String> {
    let path = crate::runtime_settings::settings_path(&app.paths.config_dir);
    for candidate in [app.paths.config_dir.clone(), path.clone()] {
        match tokio::fs::symlink_metadata(candidate).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("settings symlink not allowed".into())
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("settings snapshot failed".into()),
        }
    }
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("settings snapshot failed".into()),
    }
}

pub async fn buddy_trajectory_compare_exchange(
    app: &AppState,
    expected: &Option<Vec<u8>>,
    replacement: &Option<Vec<u8>>,
) -> Result<(), String> {
    let _guard = BUDDY_TRAJECTORY_WRITE_LOCK.lock().await;
    let settings = match replacement {
        Some(bytes) => buddy_trajectory_parse(bytes)?,
        None => crate::runtime_settings::TrajectoryRuntimeSettings::default(),
    };
    crate::runtime_settings::validate(&settings)?;
    if &buddy_trajectory_snapshot(app).await? != expected {
        return Err("settings version mismatch".into());
    }
    let path = crate::runtime_settings::settings_path(&app.paths.config_dir);
    match replacement {
        Some(bytes) => atomic_write(
            &path,
            std::str::from_utf8(bytes).map_err(|_| "invalid settings encoding")?,
        )
        .await
        .map_err(|_| "settings persistence failed".to_string())?,
        None => match tokio::fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("settings persistence failed".into()),
        },
    }
    crate::runtime_settings::install_live(&settings);
    Ok(())
}

/// Serializes every write of the trajectory runtime settings file (HTTP settings saves and Buddy's
/// compare-and-exchange).
pub static BUDDY_TRAJECTORY_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
