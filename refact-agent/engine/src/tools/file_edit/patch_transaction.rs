use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::editor_link::OpenFile;
use crate::file_activity::{begin_locked_writes, lock_paths, WriteIntent, WriteKind};
use crate::files_in_workspace::{create_in_chat_editor, open_in_chat_editor};
use crate::global_context::GlobalContext;
use super::auxiliary::{refuse_second_editor, refuse_unsaved_editor_buffer};
use super::tool_apply_patch::ApplyPatchResult;

/// The last look at a file before it is replaced, moved or deleted on disk. What comes before that
/// in a patch may take a while, above all in an editor, and others go on working meanwhile.
async fn refuse_changed(
    gcx: &Arc<GlobalContext>,
    actor: Option<&str>,
    path: &Path,
    expected: &str,
) -> Result<(), String> {
    refuse_unsaved_editor_buffer(gcx.clone(), actor, path).await?;
    // This comes second because it answers at once.
    refuse_changed_disk(path, expected).await
}

async fn refuse_changed_disk(path: &Path, expected: &str) -> Result<(), String> {
    let current = tokio::fs::read(path)
        .await
        .map_err(|error| format!("Failed to inspect file: {path:?}\nERROR: {error}"))?;
    if current == expected.as_bytes() {
        return Ok(());
    }
    Err(format!(
        "⚠️ {path:?} was modified since last read. 💡 Use cat() to re-read the file and retry"
    ))
}

/// Carries out the plan. Where the chat's editor changed the text of an update, the plan is
/// corrected to what the file holds.
pub(super) async fn apply(
    gcx: Arc<GlobalContext>,
    plan: &mut ApplyPatchResult,
) -> Result<(), String> {
    let mut initial: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
    for result in &plan.file_results {
        match result.action {
            "add" => {
                initial.entry(result.path.clone()).or_insert(None);
            }
            "rename" => {
                let source = result
                    .chunks
                    .first()
                    .ok_or("patch move has no source")?
                    .file_name
                    .clone();
                initial
                    .entry(source.into())
                    .or_insert_with(|| Some(result.before.clone()));
                initial.entry(result.path.clone()).or_insert(None);
            }
            _ => {
                initial
                    .entry(result.path.clone())
                    .or_insert_with(|| Some(result.before.clone()));
            }
        }
    }
    if initial.is_empty() {
        return Ok(());
    }
    let actor = crate::file_activity::current_actor();
    let linked = gcx.editor_links.current().is_some();
    if !linked {
        for (path, before) in &initial {
            if before.is_some() {
                refuse_unsaved_editor_buffer(gcx.clone(), actor.as_deref(), path).await?;
            }
        }
    }
    let paths: Vec<_> = initial
        .iter()
        .map(|(path, before)| {
            (
                path.clone(),
                if before.is_some() {
                    WriteIntent::Contextual
                } else {
                    WriteIntent::Create
                },
            )
        })
        .collect();
    let locks = lock_paths(&paths).await?;
    let mut open: BTreeMap<PathBuf, OpenFile> = BTreeMap::new();
    if linked {
        for (path, before) in &initial {
            if before.is_none() {
                continue;
            }
            if plan.only_writes(path) {
                if let Some(file) = open_in_chat_editor(&gcx, path).await? {
                    refuse_second_editor(&gcx, path, &file).await?;
                    open.insert(path.clone(), file);
                    continue;
                }
            }
            refuse_unsaved_editor_buffer(gcx.clone(), actor.as_deref(), path).await?;
        }
    }
    let shown = open
        .iter()
        .map(|(path, file)| Ok((path.clone(), file.view()?)))
        .collect::<Result<_, String>>()?;
    let guards =
        begin_locked_writes(actor.as_deref(), &paths, "apply_patch", locks, &shown).await?;
    drop(shown);
    let mut guards: BTreeMap<_, _> = paths
        .into_iter()
        .map(|(path, _)| path)
        .zip(guards)
        .collect();
    let mut identities = std::collections::HashSet::new();
    for guard in guards.values() {
        if !identities.insert(guard.key()) {
            return Err(
                "patch paths alias the same physical file; combine edits under one path".into(),
            );
        }
    }
    for (path, expected) in &initial {
        if let Some(file) = open.get(path) {
            if expected.as_deref() != Some(file.text()) {
                return Err(format!(
                    "patch preimage changed at {}; reread before retrying",
                    path.display()
                ));
            }
            continue;
        }
        let current = match tokio::fs::read_to_string(path).await {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        if &current != expected {
            return Err(format!(
                "patch preimage changed at {}; reread before retrying",
                path.display()
            ));
        }
        if let Some(current) = current {
            if crate::files_in_workspace::get_file_text_from_memory_or_disk(gcx.clone(), path)
                .await?
                != current
            {
                return Err(format!(
                    "patch buffer differs from disk at {}",
                    path.display()
                ));
            }
        }
    }
    let new_in_editor: Vec<_> = initial
        .iter()
        .filter(|(path, before)| before.is_none() && plan.only_writes(path))
        .map(|(path, _)| path.clone())
        .collect();
    let mut done: Vec<String> = Vec::new();
    let operations = plan.file_results.len();
    for result in &mut plan.file_results {
        let operation: Result<(), String> = async {
            if let Some(file) = open.get_mut(&result.path) {
                if file.text() != result.before {
                    return Err(
                        "the editor changed the text after the previous update in this patch"
                            .into(),
                    );
                }
                let guard = guards.get_mut(&result.path).ok_or("missing patch guard")?;
                file.write(guard, &result.after).await?;
                super::undo_history::record_edit(
                    &result.path,
                    Some(&result.before),
                    Some(file.text()),
                );
                result.take_text(file.text())?;
                crate::files_in_workspace::remove_memory_document_for_path(
                    gcx.clone(),
                    &result.path,
                )
                .await;
                return Ok(());
            }
            let source = if result.action == "rename" {
                Some(PathBuf::from(
                    &result
                        .chunks
                        .first()
                        .ok_or("patch move has no source")?
                        .file_name,
                ))
            } else {
                None
            };
            // A file is added only if there is none.
            let replaced = source
                .as_ref()
                .or((result.action != "add").then_some(&result.path));
            if let Some(path) = replaced {
                refuse_changed(&gcx, actor.as_deref(), path, &result.before).await?;
            }
            if result.action == "delete" {
                tokio::fs::remove_file(&result.path)
                    .await
                    .map_err(|error| error.to_string())?;
                guards
                    .get_mut(&result.path)
                    .ok_or("missing patch guard")?
                    .record_bytes(WriteKind::Deleted, None);
            } else {
                super::auxiliary::create_parent_dir(&gcx, &result.path).await?;
                let new_file = if new_in_editor.contains(&result.path) {
                    create_in_chat_editor(&gcx, &result.path, &result.after).await?
                } else {
                    None
                };
                if let Some(mut file) = new_file {
                    let guard = guards.get_mut(&result.path).ok_or("missing patch guard")?;
                    let written = file.write(guard, &result.after).await;
                    if written.is_err() && !file.is_unknown() {
                        return written;
                    }
                    let file = open.entry(result.path.clone()).or_insert(file);
                    written?;
                    super::undo_history::record_edit(&result.path, None, Some(file.text()));
                    result.take_text(file.text())?;
                    crate::files_in_workspace::remove_memory_document_for_path(
                        gcx.clone(),
                        &result.path,
                    )
                    .await;
                    return Ok(());
                }
                let mode = if result.action == "add" || source.is_some() {
                    crate::file_activity::ReplaceMode::CreateNew
                } else {
                    crate::file_activity::ReplaceMode::Replace
                };
                crate::file_activity::write_file_durably(
                    &result.path,
                    result.after.as_bytes(),
                    mode,
                )
                .await?;
                guards
                    .get_mut(&result.path)
                    .ok_or("missing patch guard")?
                    .record_bytes(
                        if result.action == "update" {
                            WriteKind::Modified
                        } else {
                            WriteKind::Created
                        },
                        Some(result.after.as_bytes()),
                    );
                super::undo_history::record_edit(
                    &result.path,
                    (result.action == "update").then_some(result.before.as_str()),
                    Some(&result.after),
                );
                if let Some(source) = source.as_ref() {
                    let metadata = tokio::fs::metadata(&source)
                        .await
                        .map_err(|error| error.to_string())?;
                    tokio::fs::set_permissions(&result.path, metadata.permissions())
                        .await
                        .map_err(|error| error.to_string())?;
                    // Writing the new file took its time as well.
                    refuse_changed_disk(source, &result.before).await?;
                    tokio::fs::remove_file(&source)
                        .await
                        .map_err(|error| error.to_string())?;
                    guards
                        .get_mut(source)
                        .ok_or("missing patch source guard")?
                        .record_bytes(WriteKind::Deleted, None);
                    crate::files_in_workspace::remove_memory_document_for_path(
                        gcx.clone(),
                        &source,
                    )
                    .await;
                }
            }
            crate::files_in_workspace::remove_memory_document_for_path(gcx.clone(), &result.path)
                .await;
            Ok(())
        }
        .await;
        if let Err(error) = operation {
            let mut changed = Vec::new();
            let mut unchanged = Vec::new();
            let mut unknown = Vec::new();
            for (path, before) in &initial {
                if let Some(file) = open.get(path) {
                    let list = if file.is_unknown() {
                        &mut unknown
                    } else if before.as_deref() == Some(file.text()) {
                        &mut unchanged
                    } else {
                        &mut changed
                    };
                    list.push(path.display().to_string());
                    continue;
                }
                let current = match tokio::fs::read(path).await {
                    Ok(bytes) => Some(bytes),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(_) => {
                        unknown.push(path.display().to_string());
                        continue;
                    }
                };
                if current.as_deref() == before.as_deref().map(str::as_bytes) {
                    unchanged.push(path.display().to_string());
                } else {
                    changed.push(path.display().to_string());
                }
            }
            let so_far = match done.as_slice() {
                [] => String::new(),
                done => format!(" (done: {})", done.join(", ")),
            };
            return Err(format!(
                "patch is not atomic and stopped at {} after {} of {operations} operations{so_far}: {error}. Changed: [{}]. Unchanged: [{}]. Unknown: [{}]. Lists reflect observed {} content, not successful completion. The failed operation may have changed a file before reporting an error; durability is unconfirmed. Inspect changed and unknown paths before retrying.",
                result.path.display(),
                done.len(),
                changed.join(", "),
                unchanged.join(", "),
                unknown.join(", "),
                if open.is_empty() { "disk" } else { "disk and editor" },
            ));
        }
        done.push(format!("{} {}", result.action, result.path.display()));
    }
    if !open.is_empty() {
        let chunks = plan.file_results.iter().flat_map(|result| &result.chunks);
        plan.all_chunks = chunks.cloned().collect();
    }
    super::auxiliary::fast_enqueue_for_edit(gcx, &initial.into_keys().collect::<Vec<_>>()).await
}
