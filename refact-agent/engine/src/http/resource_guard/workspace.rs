use std::fs;
use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde::Deserialize;

use crate::app_state::AppState;

use super::request::{body, query, required};
use super::DENIED;

pub fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| {
            let Component::Normal(name) = part else {
                return false;
            };
            let Some(name) = name.to_str() else {
                return false;
            };
            !name.contains(['\\', ':'])
                && !name.chars().any(char::is_control)
                && !name.ends_with([' ', '.'])
                && !name.eq_ignore_ascii_case(".refact")
                && !name.eq_ignore_ascii_case(".git")
        })
}

pub async fn validate_path(root: &Path, path: &Path) -> Result<(), StatusCode> {
    check(root, path, false).await
}

pub fn safe_git_path(root: &Path, relative: &Path) -> bool {
    safe_relative(relative) && check_sync(root, &root.join(relative), true).is_ok()
}

async fn check(root: &Path, path: &Path, missing: bool) -> Result<(), StatusCode> {
    let root = root.to_path_buf();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || check_sync(&root, &path, missing))
        .await
        .map_err(|_| super::UNAVAILABLE)?
}

pub(super) fn check_sync(root: &Path, path: &Path, missing: bool) -> Result<(), StatusCode> {
    if !root.is_absolute() || !path.is_absolute() {
        return Err(DENIED);
    }
    let relative = dunce::simplified(path)
        .strip_prefix(dunce::simplified(root))
        .map_err(|_| DENIED)?;
    if !relative.as_os_str().is_empty() && !safe_relative(relative) {
        return Err(DENIED);
    }
    let mut current = fs::canonicalize(root).map_err(|_| DENIED)?;
    for name in relative {
        current.push(name);
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(e) if missing && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(DENIED),
        };
        if !meta.is_dir() && !meta.is_file() {
            return Err(DENIED);
        }
        #[cfg(unix)]
        if meta.is_file() && std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return Err(DENIED);
        }
    }
    let resolved = fs::canonicalize(path).map_err(|_| DENIED)?;
    if resolved != current {
        return Err(DENIED);
    }
    Ok(())
}

#[derive(Deserialize)]
struct FileQuery {
    path: String,
}

#[derive(Deserialize)]
struct GitQuery {
    root: Option<PathBuf>,
    path: Option<PathBuf>,
    rev: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
}

async fn git_root(
    app: &AppState,
    root: &Path,
    selected: Option<&Path>,
) -> Result<PathBuf, StatusCode> {
    let requested = selected.unwrap_or(root);
    validate_path(root, requested).await?;
    let roots = app
        .gcx
        .documents_state
        .workspace_vcs_roots
        .lock()
        .unwrap()
        .clone();
    for repo in &roots {
        validate_path(root, repo).await?;
    }
    if !roots.is_empty() && !roots.iter().any(|repo| repo == requested) {
        return Err(DENIED);
    }
    if !tokio::fs::try_exists(requested.join(".git"))
        .await
        .map_err(|_| DENIED)?
    {
        return Err(DENIED);
    }
    Ok(requested.to_path_buf())
}

fn revision(value: &str) -> bool {
    matches!(value, "HEAD" | "WORKTREE" | "INDEX")
        || (matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

pub(super) async fn authorize(
    app: &AppState,
    root: &Path,
    template: &str,
    request: &mut Request<Body>,
) -> Result<(), StatusCode> {
    match template {
        // The handler authorizes the stored and proposed records at the requested revision.
        "/workspaces" | "/workspaces/:workspace_id" => Ok(()),
        "/files/read" => validate_path(root, Path::new(&query::<FileQuery>(request)?.path)).await,
        "/files/open" | "/files/write" | "/files/browse" | "/code-edit" | "/fullpath" => {
            let json = body(request).await?;
            let key = if template == "/code-edit" {
                "cursor_file"
            } else {
                "path"
            };
            let raw = required(&json, key)?;
            let path = Path::new(raw);
            if template == "/fullpath"
                && crate::files_correction::preprocess_path_for_normalization(raw.trim().to_owned())
                    != raw
            {
                return Err(DENIED);
            }
            validate_path(root, path).await
        }
        "/file_edit_tool_dry_run" => {
            let json = body(request).await?;
            let create = match required(&json, "tool_name")? {
                "create_textdoc" => true,
                "update_textdoc"
                | "update_textdoc_by_lines"
                | "update_textdoc_anchored"
                | "update_textdoc_regex" => false,
                _ => return Err(DENIED),
            };
            let raw = required(&json["tool_args"], "path")?;
            if crate::files_correction::preprocess_path_for_normalization(raw.trim().to_owned())
                != raw
            {
                return Err(DENIED);
            }
            check(root, Path::new(raw), create).await
        }
        "/git/status" | "/git/log" | "/git/branches" | "/git/commit" | "/git/file" => {
            let query: GitQuery = query(request)?;
            let repo = git_root(app, root, query.root.as_deref()).await?;
            if query.rev.as_deref().is_some_and(|value| !revision(value))
                || query
                    .reference
                    .as_deref()
                    .is_some_and(|value| value.contains(':') || !safe_relative(Path::new(value)))
            {
                return Err(DENIED);
            }
            if let Some(path) = query.path {
                if !safe_relative(&path) || path.to_str().is_none_or(|name| name.trim() != name) {
                    return Err(DENIED);
                }
                check(&repo, &repo.join(path), true).await?;
            } else if template == "/git/file" {
                return Err(DENIED);
            }
            Ok(())
        }
        "/git/stage" | "/git/unstage" => {
            let json = body(request).await?;
            let repo = git_root(app, root, Some(Path::new(required(&json, "root")?))).await?;
            let paths = json["paths"]
                .as_array()
                .filter(|paths| !paths.is_empty())
                .ok_or(DENIED)?;
            for value in paths {
                let raw = value.as_str().ok_or(DENIED)?;
                if !safe_relative(Path::new(raw)) || raw.contains(['*', '?', '[', ']']) {
                    return Err(DENIED);
                }
                let path = repo.join(raw);
                check(&repo, &path, true).await?;
                if tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|meta| meta.is_dir())
                {
                    return Err(DENIED);
                }
            }
            Ok(())
        }
        _ => Err(DENIED),
    }
}
