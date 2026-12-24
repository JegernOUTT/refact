//! What a proposed change would replace or delete. Only the disk knows, and whoever allows the change
//! has to.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::fs;

use crate::client::PermissionRequest;
use crate::update::{FileDiff, ToolContent};

const MAX_BYTES: u64 = 256 * 1024;
const MAX_FILES: usize = 10_000;
/// Asking without the old text is better than not asking at all.
const PATIENCE: Duration = Duration::from_secs(2);

enum Old {
    Nothing,
    Text(String),
    Unseen(&'static str),
    Folder,
}

const UNREADABLE: Old = Old::Unseen("cannot be read");

async fn read(path: &Path) -> Old {
    match fs::metadata(path).await {
        Ok(found) if found.is_dir() => return Old::Folder,
        Ok(found) if !found.is_file() => return UNREADABLE,
        Ok(found) if found.len() > MAX_BYTES => return Old::Unseen("is too large to show"),
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Old::Nothing,
        Err(_) => return UNREADABLE,
    }
    match fs::read_to_string(path).await {
        Ok(text) => Old::Text(text),
        Err(error) if error.kind() == ErrorKind::InvalidData => Old::Unseen("is not text"),
        Err(_) => UNREADABLE,
    }
}

async fn look(path: &Path) -> Old {
    let old = tokio::time::timeout(PATIENCE, read(path)).await;
    old.unwrap_or(UNREADABLE)
}

/// `None` when there are too many to count.
async fn count_files(folder: PathBuf) -> Option<usize> {
    let (mut folders, mut files) = (vec![folder], 0);
    while let Some(folder) = folders.pop() {
        let mut entries = fs::read_dir(folder).await.ok()?;
        while let Some(entry) = entries.next_entry().await.ok()? {
            match entry.file_type().await.ok()?.is_dir() {
                true => folders.push(entry.path()),
                false => files += 1,
            }
            if files > MAX_FILES {
                return None;
            }
        }
    }
    Some(files)
}

/// Completes the request with what is lost. `root`: where the chat's tools work.
pub(super) async fn complete(request: &mut PermissionRequest, root: &Path) {
    if let Some(replaced) = complete_diffs(request).await {
        say_replaced(request, &replaced);
    }
    let Some(Value::Object(arguments)) = request.tool.raw_input.clone() else {
        return;
    };
    let path = |name: &str| {
        let path = arguments.get(name)?.as_str()?.trim();
        (!path.is_empty()).then(|| root.join(path))
    };
    match request.tool.name.as_deref() {
        Some("rm") if !is_on(&arguments, "dry_run") => {
            if let Some(path) = path("path") {
                show_deleted(request, path, is_on(&arguments, "recursive")).await;
            }
        }
        Some("mv") if is_on(&arguments, "overwrite") => {
            if let Some((from, to)) = path("source").zip(path("destination")) {
                show_overwritten(request, &from, to).await;
            }
        }
        _ => {}
    }
}

/// As the engine reads a flag.
fn is_on(arguments: &Map<String, Value>, name: &str) -> bool {
    match arguments.get(name) {
        Some(Value::Bool(on)) => *on,
        Some(Value::Number(number)) => number.as_f64() == Some(1.0),
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "true" | "t" | "yes" | "y" | "on" | "1"
        ),
        _ => false,
    }
}

fn say(request: &mut PermissionRequest, line: String) {
    let lines: Vec<_> = std::iter::once(line)
        .chain(request.description.take())
        .collect();
    request.description = Some(lines.join("\n"));
}

fn say_replaced(request: &mut PermissionRequest, replaced: &str) {
    if let Some(title) = &mut request.tool.title {
        title.push_str(&format!(" (replaces {replaced})"));
    }
    say(request, format!("Replaces {replaced}"));
}

fn show_change(request: &mut PermissionRequest, path: PathBuf, old: String, new: String) {
    let content = request.tool.content.get_or_insert_default();
    content.push(ToolContent::Diff(FileDiff {
        path,
        old_text: Some(old),
        new_text: new,
        hunks: None,
    }));
}

async fn show_deleted(request: &mut PermissionRequest, path: PathBuf, recursive: bool) {
    let name = path.display().to_string();
    match look(&path).await {
        Old::Text(text) => show_change(request, path, text, String::new()),
        Old::Unseen(why) => say(request, format!("Deletes {name}, which {why}")),
        Old::Folder if recursive => {
            let files = tokio::time::timeout(PATIENCE, count_files(path)).await;
            let files = match files.ok().flatten() {
                Some(1) => "1 file".to_owned(),
                Some(files) => format!("{files} files"),
                None => "more files than can be counted".to_owned(),
            };
            say(
                request,
                format!("Deletes the directory {name} with {files}"),
            );
        }
        // The engine refuses that.
        Old::Folder => {}
        Old::Nothing => say(request, ELSEWHERE.into()),
    }
}

const ELSEWHERE: &str =
    "There is no such path. Refact may find one of this name elsewhere in the project";

async fn show_overwritten(request: &mut PermissionRequest, from: &Path, to: PathBuf) {
    let why = match look(&to).await {
        Old::Text(old) => {
            let new = match look(from).await {
                Old::Text(new) => new,
                _ => String::new(),
            };
            show_change(request, to, old, new);
            String::new()
        }
        Old::Unseen(why) => format!(", which {why}"),
        // The engine refuses that.
        Old::Folder => return,
        Old::Nothing => {
            if !to.parent().is_some_and(Path::is_dir) {
                say(request, ELSEWHERE.into());
            }
            return;
        }
    };
    say_replaced(request, &format!("the existing file{why}"));
}

/// Completes the diffs that say "new file" or "deleted file". A tool that writes a new file also
/// overwrites one that exists. Returns what a new file would replace.
async fn complete_diffs(request: &mut PermissionRequest) -> Option<String> {
    let mut replaced = None;
    for part in request.tool.content.iter_mut().flatten() {
        let ToolContent::Diff(diff) = part else {
            continue;
        };
        let is_new = diff.old_text.is_none();
        if !is_new && !diff.is_empty() {
            continue;
        }
        let (text, why) = match look(&diff.path).await {
            Old::Nothing => continue,
            Old::Text(text) => (text, String::new()),
            Old::Unseen(why) => (String::new(), format!(", which {why}")),
            Old::Folder => (String::new(), ", which cannot be read".into()),
        };
        diff.old_text = Some(text);
        diff.hunks = None;
        if is_new {
            replaced = Some(format!("the existing file{why}"));
        }
    }
    replaced
}
