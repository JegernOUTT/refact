use std::io::Write;

use refact_core::chat_types::probe_image_dimensions;
use sha2::{Digest, Sha256};
use tokio::fs;

use crate::app_state::AppState;
use crate::python_tool::{
    run_output,
    workspace::{artifact_path_checked, PythonWorkspace},
};

#[cfg(windows)]
fn tempfile_windows_path(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};

    // tempfile passes the spelling directly to Win32. As with Rust's native fs calls,
    // use the extended namespace for long paths, without following filesystem links.
    if path.as_os_str().encode_wide().count() < 248 {
        return Ok(path.to_owned());
    }
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid image artifact path",
        )
    };
    if !path.is_absolute() {
        return Err(invalid());
    }
    let absolute = std::path::absolute(path)?;
    let mut components = absolute.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(invalid());
    };
    let (prefix, skip) = match prefix.kind() {
        Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _) => return Ok(absolute),
        Prefix::Disk(_) => (r"\\?\", 0),
        Prefix::UNC(_, _) => (r"\\?\UNC\", 2),
        _ => return Err(invalid()),
    };
    for component in components {
        if component == Component::RootDir {
            continue;
        }
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        let name = name.to_string_lossy();
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ');
        let stem = stem.to_ascii_uppercase();
        let reserved = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|suffix| {
                matches!(suffix.as_bytes(), [b'0'..=b'9']) || matches!(suffix, "¹" | "²" | "³")
            });
        if name.ends_with([' ', '.'])
            || name.contains([':', '<', '>', '"', '/', '\\', '|', '?', '*'])
            || name.chars().any(|c| c <= '\u{1f}')
            || reserved
        {
            return Err(invalid());
        }
    }
    let wide: Vec<_> = prefix
        .encode_utf16()
        .chain(absolute.as_os_str().encode_wide().skip(skip))
        .collect();
    Ok(std::ffi::OsString::from_wide(&wide).into())
}

#[cfg(all(test, windows))]
#[test]
fn long_artifact_paths_distinguish_unicode_spaces_from_dos_device_names() {
    let temp = crate::test_paths::tempdir();
    let root = temp.path().join("x".repeat(160)).join("y".repeat(100));
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("CON\u{2003}.png");
    std::fs::write(&file, b"image").unwrap();
    assert_eq!(
        std::fs::read(tempfile_windows_path(&file).unwrap()).unwrap(),
        b"image"
    );
    for reserved in ["CON.png", "CON .png"] {
        assert_eq!(
            tempfile_windows_path(&root.join(reserved))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
}

pub(super) const MAX_NAME_LEN: usize = "model-image-".len() + 64 + ".webp".len();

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
) -> Result<String, String> {
    let name = image_filename(mime, bytes)?;
    let workspace = PythonWorkspace::for_chat(app, chat_id).await?;
    workspace.ensure_dirs().await?;
    let root = workspace.artifacts_dir();
    let path = root.join(&name);
    artifact_path_checked(&root, &path).await?;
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
        let staging_dir = workspace.dir();
        #[cfg(windows)]
        let (staging_dir, path) = (
            tempfile_windows_path(staging_dir)?,
            tempfile_windows_path(&path)?,
        );
        let mut staged = tempfile::NamedTempFile::new_in(staging_dir)?;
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

    #[tokio::test]
    #[serial_test::serial(runtime_settings)]
    async fn r11_image_artifact_write_rejects_warm_malformed_settings() {
        use crate::tools::tool_python::tests::{fixture, warm_malformed_workspace};
        let (dir, app, _ccx) = fixture().await;
        let workspace = warm_malformed_workspace(dir.path(), &app).await;
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jF2sAAAAASUVORK5CYII=").unwrap();
        let error = save(&app, "python-test", "image/png", &png)
            .await
            .unwrap_err();
        assert_eq!(error, "project coordination settings invalid");
        assert!(!workspace.artifacts_dir().exists());
    }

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
