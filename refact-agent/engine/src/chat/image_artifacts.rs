use std::io::Write;

use refact_core::chat_types::{probe_image_dimensions, ChatMessage};
use sha2::{Digest, Sha256};
use tokio::fs;

use crate::app_state::AppState;
use crate::privacy::records;
use crate::python_tool::{
    run_output,
    workspace::{artifact_path_checked, PythonWorkspace},
};

fn image_filename(mime: &str, bytes: &[u8]) -> Result<String, String> {
    let format = image::guess_format(bytes).map_err(|_| "Unsupported image artifact format")?;
    let extension = match (mime, format) {
        ("image/png", image::ImageFormat::Png) => "png",
        ("image/jpeg" | "image/jpg", image::ImageFormat::Jpeg) => "jpg",
        ("image/gif", image::ImageFormat::Gif) => "gif",
        ("image/webp", image::ImageFormat::WebP) => "webp",
        _ => return Err("Image artifact MIME type does not match the image".into()),
    };
    probe_image_dimensions(bytes)?;
    Ok(format!(
        "model-image-{}.{extension}",
        hex::encode(Sha256::digest(bytes))
    ))
}

pub(super) async fn save(
    app: &AppState,
    chat_id: &str,
    mime: &str,
    bytes: &[u8],
    messages: &[ChatMessage],
) -> Result<String, String> {
    let name = image_filename(mime, bytes)?;
    let reads = refact_privacy::records_from_messages(messages)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|(_, record)| record)
        .collect::<Vec<_>>();
    let workspace = PythonWorkspace::for_chat(app, chat_id).await?;
    workspace.ensure_dirs().await?;
    let root = workspace.artifacts_dir();
    let path = root.join(&name);
    artifact_path_checked(&root, &path).await?;
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    let zones = match session {
        Some(session) => session.lock().await.derived_privacy_zones.clone(),
        None => records::new_derived_privacy_zones(),
    };
    records::merge_derived_zones(
        &app.gcx,
        &zones,
        reads
            .into_iter()
            .filter(|record| record.zone != "normal")
            .map(|record| {
                (
                    path.clone(),
                    records::DerivedZone {
                        zone: record.zone,
                        origin: Some(record.path),
                    },
                )
            }),
    )?;
    run_output::save_ledger(workspace.dir(), [path.clone()], &app.gcx, &zones).await?;
    match fs::symlink_metadata(&path).await {
        Ok(meta) if !meta.is_file() || run_output::is_reparse_point(&meta) => {
            return Err("Image artifact path is not a regular file".into());
        }
        Ok(meta) if meta.len() == bytes.len() as u64 => {
            if fs::read(&path).await.map_err(|e| e.to_string())? == bytes {
                return Ok(name);
            }
            return Err("Image artifact was modified; use a copy to edit model images".into());
        }
        Ok(_) => return Err("Image artifact was modified; use a copy to edit model images".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let bytes = bytes.to_vec();
    let published = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut staged = tempfile::NamedTempFile::new_in(workspace.dir())?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        match staged.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(&path)?;
                if meta.is_file()
                    && !run_output::is_reparse_point(&meta)
                    && meta.len() == bytes.len() as u64
                    && std::fs::read(&path)? == bytes
                {
                    Ok(())
                } else {
                    Err(error.error)
                }
            }
            Err(error) => Err(error.error),
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    published.map_err(|e| e.to_string())?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    #[test]
    fn artifact_name_is_stable_and_rejects_mislabeled_images() {
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jF2sAAAAASUVORK5CYII=").unwrap();
        let name = image_filename("image/png", &png).unwrap();
        assert!(name.starts_with("model-image-"));
        assert!(name.ends_with(".png"));
        assert_eq!(name, image_filename("image/png", &png).unwrap());
        assert!(image_filename("image/jpeg", &png).is_err());
        assert!(image_filename("image/png", b"invalid").is_err());
    }
}
