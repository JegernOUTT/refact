use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::fs;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::global_context::GlobalContext;
use crate::postprocessing::pp_command_output::OutputFilter;
use crate::tasks::{board_lock, storage};
use crate::tools::tools_description::{
    json_schema_from_params, Tool, ToolDesc, ToolSource, ToolSourceType,
};

const DOCUMENTS_DIR: &str = "documents";
const HISTORY_DIR: &str = ".history";
const DELETED_DIR: &str = "_deleted";
const DOCUMENTS_LOCK_FILE: &str = "documents.lock";
const HISTORY_CAP: usize = 20;
const VALID_KINDS: [&str; 6] = ["plan", "design", "runbook", "brief", "postmortem", "spec"];

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct DocumentFrontmatter {
    name: String,
    slug: String,
    kind: String,
    created_at: String,
    updated_at: String,
    author_role: String,
    pinned: bool,
    version: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    relevant_cards: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskDocument {
    pub(crate) frontmatter: DocumentFrontmatter,
    pub(crate) content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryItem {
    version: u64,
    updated_at: String,
    snapshot_at: String,
    path: PathBuf,
    deleted: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskDocumentUpdateError {
    VersionConflict {
        expected_version: u64,
        actual_version: u64,
    },
    InvalidInput(String),
    NotFound(String),
    Other(String),
}

impl From<String> for TaskDocumentUpdateError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<storage::TaskDirLookupError> for TaskDocumentUpdateError {
    fn from(error: storage::TaskDirLookupError) -> Self {
        match error {
            storage::TaskDirLookupError::InvalidId(message) => Self::InvalidInput(message),
            storage::TaskDirLookupError::NotFound(message) => Self::NotFound(message),
            storage::TaskDirLookupError::Other(message) => Self::Other(message),
        }
    }
}

impl std::fmt::Display for TaskDocumentUpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionConflict {
                expected_version,
                actual_version,
            } => write!(
                f,
                "task document version conflict: expected {}, actual {}",
                expected_version, actual_version
            ),
            Self::InvalidInput(error) | Self::NotFound(error) | Self::Other(error) => {
                f.write_str(error)
            }
        }
    }
}

type DocumentNotification = (Arc<GlobalContext>, String, String);

async fn mutate_documents<T, E, F>(
    documents_dir: &Path,
    notification: Option<DocumentNotification>,
    mutation: F,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<String> + Send + 'static,
    F: FnOnce(PathBuf) -> Result<T, E> + Send + 'static,
{
    let task_dir = documents_dir
        .parent()
        .ok_or_else(|| "task documents directory has no parent".to_string())?;
    let guard = board_lock::acquire(task_dir, DOCUMENTS_LOCK_FILE).await?;
    let runtime = tokio::runtime::Handle::current();
    let transaction = tokio::task::spawn_blocking(move || {
        let result = mutation(guard.dir().join(DOCUMENTS_DIR));
        if result.is_ok() {
            if let Some((gcx, task_id, slug)) = notification {
                runtime.block_on(crate::tasks::events::emit_task_document_changed(
                    gcx,
                    &task_id,
                    Some(&slug),
                ));
            }
        }
        drop(guard);
        result
    });
    transaction
        .await
        .map_err(|e| E::from(format!("document mutation worker failed: {}", e)))?
}

fn make_source() -> ToolSource {
    ToolSource {
        source_type: ToolSourceType::Builtin,
        config_path: String::new(),
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn now_filename_stamp() -> String {
    now_rfc3339().replace(':', "-")
}

fn validate_slug(slug: &str) -> Result<(), String> {
    if slug.is_empty() {
        return Err("slug cannot be empty".to_string());
    }
    if !slug
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(
            "slug must contain only alphanumeric characters, hyphens, or underscores".to_string(),
        );
    }
    Ok(())
}

fn validate_kind(kind: &str) -> Result<(), String> {
    if VALID_KINDS.contains(&kind) {
        Ok(())
    } else {
        Err(format!(
            "invalid kind `{}`. Must be one of: {}",
            kind,
            VALID_KINDS.join(", ")
        ))
    }
}

pub(crate) fn document_path(documents_dir: &Path, slug: &str) -> PathBuf {
    documents_dir.join(format!("{}.md", slug))
}

fn history_dir(documents_dir: &Path) -> PathBuf {
    documents_dir.join(HISTORY_DIR)
}

fn deleted_dir(documents_dir: &Path) -> PathBuf {
    history_dir(documents_dir).join(DELETED_DIR)
}

fn yaml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn render_document(document: &TaskDocument) -> String {
    let fm = &document.frontmatter;
    let mut output = String::from("---\n");
    output.push_str(&format!("name: {}\n", yaml_string(&fm.name)));
    output.push_str(&format!("slug: {}\n", yaml_string(&fm.slug)));
    output.push_str(&format!("kind: {}\n", yaml_string(&fm.kind)));
    output.push_str(&format!("created_at: {}\n", yaml_string(&fm.created_at)));
    output.push_str(&format!("updated_at: {}\n", yaml_string(&fm.updated_at)));
    output.push_str(&format!("author_role: {}\n", yaml_string(&fm.author_role)));
    output.push_str(&format!("pinned: {}\n", fm.pinned));
    output.push_str(&format!("version: {}\n", fm.version));
    if !fm.relevant_cards.is_empty() {
        let cards = fm
            .relevant_cards
            .iter()
            .map(|card| yaml_string(card))
            .collect::<Vec<_>>()
            .join(", ");
        output.push_str(&format!("relevant_cards: [{}]\n", cards));
    }
    output.push_str("---\n\n");
    output.push_str(&document.content);
    output
}

fn split_frontmatter(raw: &str) -> Result<(&str, &str), String> {
    let rest = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
        .ok_or_else(|| "document is missing YAML frontmatter".to_string())?;
    if let Some(index) = rest.find("\n---\n") {
        return Ok((&rest[..index], &rest[index + 5..]));
    }
    if let Some(index) = rest.find("\r\n---\r\n") {
        return Ok((&rest[..index], &rest[index + 7..]));
    }
    Err("document frontmatter is not terminated".to_string())
}

fn parse_document(raw: &str) -> Result<TaskDocument, String> {
    let (frontmatter, content) = split_frontmatter(raw)?;
    let frontmatter: DocumentFrontmatter =
        serde_yaml::from_str(frontmatter).map_err(|e| format!("invalid frontmatter: {}", e))?;
    validate_slug(&frontmatter.slug)?;
    validate_kind(&frontmatter.kind)?;
    let content = content
        .strip_prefix("\r\n")
        .or_else(|| content.strip_prefix('\n'))
        .unwrap_or(content);
    Ok(TaskDocument {
        frontmatter,
        content: content.to_string(),
    })
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "document destination has no parent".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create document directory: {}", e))?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".task-document-").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder
        .tempfile_in(parent)
        .map_err(|e| format!("failed to create temporary document: {}", e))?;
    if let Ok(metadata) = std::fs::metadata(path) {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())
            .map_err(|e| format!("failed to preserve document permissions: {}", e))?;
    }
    temporary
        .write_all(content.as_bytes())
        .map_err(|e| format!("failed to write temporary document: {}", e))?;
    temporary
        .persist(path)
        .map_err(|e| format!("failed to replace document: {}", e.error))?;
    Ok(())
}

async fn read_document(path: &Path) -> Result<TaskDocument, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_document_blocking(&path))
        .await
        .map_err(|e| format!("document read worker failed: {}", e))?
}

fn read_document_blocking(path: &Path) -> Result<TaskDocument, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    parse_document(&raw)
}

fn read_active_document_blocking(
    documents_dir: &Path,
    slug: &str,
) -> Result<TaskDocument, TaskDocumentUpdateError> {
    validate_slug(slug).map_err(TaskDocumentUpdateError::InvalidInput)?;
    let path = document_path(documents_dir, slug);
    let raw = std::fs::read_to_string(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            TaskDocumentUpdateError::NotFound(format!("document `{slug}` does not exist"))
        } else {
            TaskDocumentUpdateError::Other(format!("failed to read {}: {error}", path.display()))
        }
    })?;
    Ok(parse_document(&raw)?)
}

fn write_document(path: &Path, document: &TaskDocument) -> Result<(), String> {
    atomic_write(path, &render_document(document))
}

fn list_history_files_in(
    dir: &Path,
    slug: &str,
    deleted: bool,
) -> Result<Vec<HistoryItem>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("failed to read {}: {}", dir.display(), e))?;
    let prefix = format!("{}__", slug);
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read {}: {}", dir.display(), e))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !file_name.starts_with(&prefix) || !file_name.ends_with(".md") {
            continue;
        }
        let snapshot_at = file_name[prefix.len()..file_name.len() - 3].to_string();
        let document = read_document_blocking(&path)?;
        items.push(HistoryItem {
            version: document.frontmatter.version,
            updated_at: document.frontmatter.updated_at,
            snapshot_at,
            path,
            deleted,
        });
    }
    items.sort_by(|a, b| a.snapshot_at.cmp(&b.snapshot_at));
    Ok(items)
}

fn list_history_files(documents_dir: &Path, slug: &str) -> Result<Vec<HistoryItem>, String> {
    let mut items = list_history_files_in(&history_dir(documents_dir), slug, false)?;
    items.extend(list_history_files_in(
        &deleted_dir(documents_dir),
        slug,
        true,
    )?);
    items.sort_by(|a, b| a.snapshot_at.cmp(&b.snapshot_at));
    Ok(items)
}

fn cap_history(documents_dir: &Path, slug: &str) -> Result<(), String> {
    let mut items = list_history_files_in(&history_dir(documents_dir), slug, false)?;
    if items.len() <= HISTORY_CAP {
        return Ok(());
    }
    items.sort_by(|a, b| a.snapshot_at.cmp(&b.snapshot_at));
    let remove_count = items.len() - HISTORY_CAP;
    for item in items.into_iter().take(remove_count) {
        std::fs::remove_file(&item.path).map_err(|e| {
            format!(
                "failed to remove old history {}: {}",
                item.path.display(),
                e
            )
        })?;
    }
    Ok(())
}

fn snapshot_existing(documents_dir: &Path, slug: &str) -> Result<(), String> {
    let path = document_path(documents_dir, slug);
    if !path.exists() {
        return Err(format!("document `{}` does not exist", slug));
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    let history = history_dir(documents_dir);
    std::fs::create_dir_all(&history)
        .map_err(|e| format!("failed to create history directory: {}", e))?;
    let history_path = history.join(format!("{}__{}.md", slug, now_filename_stamp()));
    atomic_write(&history_path, &raw)?;
    cap_history(documents_dir, slug)
}

#[cfg(test)]
pub(crate) async fn create_document_at(
    documents_dir: &Path,
    slug: &str,
    name: &str,
    kind: &str,
    content: &str,
    pinned: bool,
    relevant_cards: Vec<String>,
    author_role: &str,
) -> Result<TaskDocument, String> {
    create_document_with_notification_at(
        documents_dir,
        slug,
        name,
        kind,
        content,
        pinned,
        relevant_cards,
        author_role,
        None,
    )
    .await
}

async fn create_document_with_notification_at(
    documents_dir: &Path,
    slug: &str,
    name: &str,
    kind: &str,
    content: &str,
    pinned: bool,
    relevant_cards: Vec<String>,
    author_role: &str,
    notification: Option<DocumentNotification>,
) -> Result<TaskDocument, String> {
    let (slug, name, kind, content, author_role) = (
        slug.to_string(),
        name.to_string(),
        kind.to_string(),
        content.to_string(),
        author_role.to_string(),
    );
    mutate_documents(documents_dir, notification, move |dir| {
        create_document_unlocked(
            &dir,
            &slug,
            &name,
            &kind,
            &content,
            pinned,
            relevant_cards,
            &author_role,
        )
    })
    .await
}

fn create_document_unlocked(
    documents_dir: &Path,
    slug: &str,
    name: &str,
    kind: &str,
    content: &str,
    pinned: bool,
    relevant_cards: Vec<String>,
    author_role: &str,
) -> Result<TaskDocument, String> {
    validate_slug(slug)?;
    validate_kind(kind)?;
    std::fs::create_dir_all(documents_dir)
        .map_err(|e| format!("failed to create documents directory: {}", e))?;
    let path = document_path(documents_dir, slug);
    if path.exists() {
        return Err(format!("document `{}` already exists", slug));
    }
    let now = now_rfc3339();
    let document = TaskDocument {
        frontmatter: DocumentFrontmatter {
            name: name.to_string(),
            slug: slug.to_string(),
            kind: kind.to_string(),
            created_at: now.clone(),
            updated_at: now,
            author_role: author_role.to_string(),
            pinned,
            version: 1,
            relevant_cards,
        },
        content: content.to_string(),
    };
    write_document(&path, &document)?;
    Ok(document)
}

#[cfg(test)]
pub(crate) async fn next_available_slug_at(
    documents_dir: &Path,
    base_slug: &str,
) -> Result<String, String> {
    validate_slug(base_slug)?;
    if !document_path(documents_dir, base_slug).exists() {
        return Ok(base_slug.to_string());
    }
    for index in 2..=999 {
        let slug = format!("{}-{}", base_slug, index);
        if !document_path(documents_dir, &slug).exists() {
            return Ok(slug);
        }
    }
    Err(format!(
        "could not allocate an available slug for `{}`",
        base_slug
    ))
}

async fn list_documents_at(documents_dir: &Path) -> Result<Vec<TaskDocument>, String> {
    if !documents_dir.exists() {
        return Ok(Vec::new());
    }
    let mut documents = Vec::new();
    let mut entries = fs::read_dir(documents_dir)
        .await
        .map_err(|e| format!("failed to read {}: {}", documents_dir.display(), e))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| format!("failed to read {}: {}", documents_dir.display(), e))?
    {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        documents.push(read_document(&path).await?);
    }
    documents.sort_by(|a, b| a.frontmatter.slug.cmp(&b.frontmatter.slug));
    Ok(documents)
}

async fn get_document_at(
    documents_dir: &Path,
    slug: &str,
    version: Option<u64>,
) -> Result<TaskDocument, String> {
    let dir = documents_dir.to_path_buf();
    let slug = slug.to_string();
    tokio::task::spawn_blocking(move || get_document_blocking(&dir, &slug, version))
        .await
        .map_err(|e| format!("document read worker failed: {}", e))?
}

fn get_document_blocking(
    documents_dir: &Path,
    slug: &str,
    version: Option<u64>,
) -> Result<TaskDocument, String> {
    validate_slug(slug)?;
    let path = document_path(documents_dir, slug);
    if version.is_none() {
        return read_document_blocking(&path);
    }
    let version = version.unwrap();
    if path.exists() {
        let document = read_document_blocking(&path)?;
        if document.frontmatter.version == version {
            return Ok(document);
        }
    }
    for item in list_history_files(documents_dir, slug)? {
        let document = read_document_blocking(&item.path)?;
        if document.frontmatter.version == version {
            return Ok(document);
        }
    }
    Err(format!("document `{}` version {} not found", slug, version))
}

async fn replace_document_content_at(
    documents_dir: &Path,
    slug: &str,
    content: String,
    pinned: Option<bool>,
    expected_version: Option<u64>,
    notification: Option<DocumentNotification>,
) -> Result<TaskDocument, TaskDocumentUpdateError> {
    let slug = slug.to_string();
    mutate_documents(documents_dir, notification, move |dir| {
        replace_document_content_unlocked(&dir, &slug, content, pinned, expected_version)
    })
    .await
}

fn replace_document_content_unlocked(
    documents_dir: &Path,
    slug: &str,
    content: String,
    pinned: Option<bool>,
    expected_version: Option<u64>,
) -> Result<TaskDocument, TaskDocumentUpdateError> {
    let mut document = read_active_document_blocking(documents_dir, slug)?;
    let path = document_path(documents_dir, slug);
    if let Some(expected_version) = expected_version {
        if expected_version != document.frontmatter.version {
            return Err(TaskDocumentUpdateError::VersionConflict {
                expected_version,
                actual_version: document.frontmatter.version,
            });
        }
    }
    let pinned_changed = pinned.is_some_and(|pinned| pinned != document.frontmatter.pinned);
    if document.content == content && !pinned_changed {
        return Ok(document);
    }
    snapshot_existing(documents_dir, slug)?;
    document.content = content;
    if let Some(pinned) = pinned {
        document.frontmatter.pinned = pinned;
    }
    document.frontmatter.version += 1;
    document.frontmatter.updated_at = now_rfc3339();
    write_document(&path, &document)?;
    Ok(document)
}

async fn update_document_at(
    documents_dir: &Path,
    slug: &str,
    content: &str,
    notification: Option<DocumentNotification>,
) -> Result<TaskDocument, String> {
    replace_document_content_at(
        documents_dir,
        slug,
        content.to_string(),
        None,
        None,
        notification,
    )
    .await
    .map_err(|e| e.to_string())
}

async fn append_document_at(
    documents_dir: &Path,
    slug: &str,
    section: &str,
    notification: Option<DocumentNotification>,
) -> Result<TaskDocument, TaskDocumentUpdateError> {
    let (slug, section) = (slug.to_string(), section.to_string());
    mutate_documents(documents_dir, notification, move |dir| {
        append_document_unlocked(&dir, &slug, &section)
    })
    .await
}

fn append_document_unlocked(
    documents_dir: &Path,
    slug: &str,
    section: &str,
) -> Result<TaskDocument, TaskDocumentUpdateError> {
    let document = read_active_document_blocking(documents_dir, slug)?;
    let trimmed = section.trim();
    let block = if trimmed.starts_with("## ") {
        trimmed.to_string()
    } else {
        format!("## Section\n\n{}", trimmed)
    };
    let mut content = document.content.trim_end_matches('\n').to_string();
    if !content.is_empty() {
        content.push_str("\n\n");
    }
    content.push_str(&block);
    content.push('\n');
    replace_document_content_unlocked(documents_dir, slug, content, None, None)
}

async fn pin_document_at(
    documents_dir: &Path,
    slug: &str,
    pinned: bool,
    notification: Option<DocumentNotification>,
) -> Result<TaskDocument, TaskDocumentUpdateError> {
    let slug = slug.to_string();
    mutate_documents(documents_dir, notification, move |dir| {
        let document = read_active_document_blocking(&dir, &slug)?;
        replace_document_content_unlocked(&dir, &slug, document.content, Some(pinned), None)
    })
    .await
}

async fn delete_document_at(
    documents_dir: &Path,
    slug: &str,
    notification: Option<DocumentNotification>,
) -> Result<PathBuf, String> {
    let slug = slug.to_string();
    mutate_documents(documents_dir, notification, move |dir| {
        delete_document_unlocked(&dir, &slug)
    })
    .await
}

fn delete_document_unlocked(documents_dir: &Path, slug: &str) -> Result<PathBuf, String> {
    validate_slug(slug)?;
    let path = document_path(documents_dir, slug);
    if !path.exists() {
        return Err(format!("document `{}` does not exist", slug));
    }
    let deleted = deleted_dir(documents_dir);
    std::fs::create_dir_all(&deleted)
        .map_err(|e| format!("failed to create deleted history directory: {}", e))?;
    let deleted_path = deleted.join(format!("{}__{}.md", slug, now_filename_stamp()));
    std::fs::rename(&path, &deleted_path)
        .map_err(|e| format!("failed to move deleted document: {}", e))?;
    Ok(deleted_path)
}

async fn history_document_at(documents_dir: &Path, slug: &str) -> Result<Vec<HistoryItem>, String> {
    validate_slug(slug)?;
    let dir = documents_dir.to_path_buf();
    let slug = slug.to_string();
    tokio::task::spawn_blocking(move || list_history_files(&dir, &slug))
        .await
        .map_err(|e| format!("document history worker failed: {}", e))?
}

fn format_document(document: &TaskDocument) -> String {
    render_document(document)
}

fn format_doc_list(documents: &[TaskDocument]) -> String {
    if documents.is_empty() {
        return "No task documents found.".to_string();
    }
    let mut output = String::from(
        "| slug | name | kind | pinned | version | updated_at |\n|---|---|---|---|---:|---|\n",
    );
    for document in documents {
        let fm = &document.frontmatter;
        output.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            fm.slug, fm.name, fm.kind, fm.pinned, fm.version, fm.updated_at
        ));
    }
    output
}

fn format_history(items: &[HistoryItem]) -> String {
    if items.is_empty() {
        return "No history found for document.".to_string();
    }
    let mut output = String::from(
        "| version | updated_at | snapshot_at | state | path |\n|---:|---|---|---|---|\n",
    );
    for item in items {
        output.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            item.version,
            item.updated_at,
            item.snapshot_at,
            if item.deleted { "deleted" } else { "history" },
            item.path.display()
        ));
    }
    output
}

async fn task_context(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    args: &HashMap<String, Value>,
) -> Result<(Arc<GlobalContext>, String, String), String> {
    let ccx_lock = ccx.lock().await;
    let gcx = ccx_lock.app.gcx.clone();
    let task_id = ccx_lock
        .task_meta
        .as_ref()
        .map(|meta| meta.task_id.clone())
        .or_else(|| {
            args.get("task_id")
                .and_then(|value| value.as_str())
                .filter(|value| !value.is_empty())
                .map(|value| value.to_string())
        })
        .ok_or_else(|| {
            "task document tools require task context or a task_id argument".to_string()
        })?;
    let author_role = match ccx_lock.task_meta.as_ref().map(|meta| meta.role.as_str()) {
        Some("planner") => "planner",
        Some("agents") | Some("agent") => "agents",
        _ => "user",
    }
    .to_string();
    Ok((gcx, task_id, author_role))
}

pub(crate) async fn documents_dir_for_task(
    gcx: Arc<GlobalContext>,
    task_id: &str,
) -> Result<PathBuf, String> {
    let task_dir = storage::find_task_dir(gcx, task_id).await?;
    Ok(task_dir.join(DOCUMENTS_DIR))
}

fn string_arg(args: &HashMap<String, Value>, name: &str) -> Result<String, String> {
    match args.get(name) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(value) => Err(format!("argument `{}` is not a string: {:?}", name, value)),
        None => Err(format!("argument `{}` is required", name)),
    }
}

fn optional_u64_arg(args: &HashMap<String, Value>, name: &str) -> Result<Option<u64>, String> {
    match args.get(name) {
        Some(Value::Number(value)) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("argument `{}` must be a non-negative integer", name)),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => value
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("argument `{}` must be a non-negative integer", name)),
        Some(Value::Null) | None => Ok(None),
        Some(value) => Err(format!(
            "argument `{}` must be a non-negative integer: {:?}",
            name, value
        )),
    }
}

fn optional_bool_arg(args: &HashMap<String, Value>, name: &str) -> Result<Option<bool>, String> {
    match args.get(name) {
        Some(Value::Null) | None => Ok(None),
        Some(value) => refact_tool_api::coerce_bool(value)
            .map(Some)
            .ok_or_else(|| match value {
                Value::String(_) => format!("argument `{}` must be true or false", name),
                _ => format!("argument `{}` must be boolean: {:?}", name, value),
            }),
    }
}

fn optional_cards_arg(args: &HashMap<String, Value>, name: &str) -> Result<Vec<String>, String> {
    match args.get(name) {
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(|value| value.trim().to_string())
                    .ok_or_else(|| format!("argument `{}` must contain only strings", name))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(|values| {
                values
                    .into_iter()
                    .filter(|value| !value.is_empty())
                    .collect()
            }),
        Some(Value::String(value)) => Ok(value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect()),
        Some(Value::Null) | None => Ok(Vec::new()),
        Some(value) => Err(format!(
            "argument `{}` must be a string or string array: {:?}",
            name, value
        )),
    }
}

fn tool_message(tool_call_id: &String, content: String) -> Vec<ContextEnum> {
    vec![ContextEnum::ChatMessage(ChatMessage {
        role: "tool".to_string(),
        content: ChatContent::SimpleText(content),
        tool_calls: None,
        tool_call_id: tool_call_id.clone(),
        output_filter: Some(OutputFilter::no_limits()),
        ..Default::default()
    })]
}

#[derive(Debug, Serialize)]
pub struct TaskDocumentSummary {
    pub slug: String,
    pub name: String,
    pub kind: String,
    pub pinned: bool,
    pub version: u64,
    pub created_at: String,
    pub updated_at: String,
    pub author_role: String,
    pub relevant_cards: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct TaskDocumentDetail {
    pub slug: String,
    pub name: String,
    pub kind: String,
    pub pinned: bool,
    pub version: u64,
    pub created_at: String,
    pub updated_at: String,
    pub author_role: String,
    pub relevant_cards: Vec<String>,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct TaskDocumentListResponse {
    pub task_id: String,
    pub documents: Vec<TaskDocumentSummary>,
}

#[derive(Debug, Serialize)]
pub struct TaskDocumentHistoryEntry {
    pub version: u64,
    pub updated_at: String,
    pub author_role: String,
    pub size_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct TaskDocumentHistoryResponse {
    pub task_id: String,
    pub slug: String,
    pub history: Vec<TaskDocumentHistoryEntry>,
}

#[derive(Deserialize)]
pub struct CreateDocumentRequest {
    pub slug: String,
    pub name: String,
    pub kind: String,
    pub content: String,
    pub pinned: Option<bool>,
    pub relevant_cards: Option<Vec<String>>,
}

fn document_to_summary(doc: &TaskDocument) -> TaskDocumentSummary {
    let fm = &doc.frontmatter;
    TaskDocumentSummary {
        slug: fm.slug.clone(),
        name: fm.name.clone(),
        kind: fm.kind.clone(),
        pinned: fm.pinned,
        version: fm.version,
        created_at: fm.created_at.clone(),
        updated_at: fm.updated_at.clone(),
        author_role: fm.author_role.clone(),
        relevant_cards: fm.relevant_cards.clone(),
    }
}

fn document_to_detail(doc: TaskDocument) -> TaskDocumentDetail {
    let fm = doc.frontmatter;
    TaskDocumentDetail {
        slug: fm.slug,
        name: fm.name,
        kind: fm.kind,
        pinned: fm.pinned,
        version: fm.version,
        created_at: fm.created_at,
        updated_at: fm.updated_at,
        author_role: fm.author_role,
        relevant_cards: fm.relevant_cards,
        content: doc.content,
    }
}

pub async fn project_task_documents(
    task: &Path,
    id: &str,
) -> Result<TaskDocumentListResponse, String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    const MAX_FRONTMATTER: u64 = 16_384;
    const MAX_DOCUMENTS: usize = 128;
    let dir = task.join(DOCUMENTS_DIR);
    let metadata = match fs::symlink_metadata(&dir).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TaskDocumentListResponse {
                task_id: id.into(),
                documents: Vec::new(),
            });
        }
        Err(error) => return Err(error.to_string()),
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("Invalid task document directory".into());
    }
    let mut entries = fs::read_dir(&dir)
        .await
        .map_err(|error| error.to_string())?;
    let mut documents = Vec::new();
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| error.to_string())?
    {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md")
            || crate::tasks::storage::require_regular_task_file(&path)
                .await
                .is_err()
        {
            continue;
        }
        if documents.len() == MAX_DOCUMENTS {
            return Err("Task document projection limit exceeded".into());
        }
        let file = fs::File::open(&path)
            .await
            .map_err(|error| error.to_string())?;
        let mut input = BufReader::new(file.take(MAX_FRONTMATTER));
        let mut header = Vec::new();
        let mut line = Vec::new();
        let mut delimited = false;
        while input
            .read_until(b'\n', &mut line)
            .await
            .map_err(|error| error.to_string())?
            > 0
        {
            let boundary = matches!(line.as_slice(), b"---\n" | b"---\r\n");
            if header.is_empty() && !boundary {
                break;
            }
            let ended = boundary && !header.is_empty();
            header.append(&mut line);
            if ended {
                delimited = true;
                break;
            }
        }
        if !delimited {
            continue;
        }
        let Ok(header) = std::str::from_utf8(&header) else {
            continue;
        };
        let Ok(document) = parse_document(header) else {
            continue;
        };
        if path.file_stem().and_then(|stem| stem.to_str())
            == Some(document.frontmatter.slug.as_str())
        {
            documents.push(document_to_summary(&document));
        }
    }
    documents.sort_by(|a, b| (&a.created_at, &a.slug).cmp(&(&b.created_at, &b.slug)));
    Ok(TaskDocumentListResponse {
        task_id: id.into(),
        documents,
    })
}

#[cfg(any(test, feature = "test-support"))]
pub async fn get_task_document_for_api(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    slug: &str,
    version: Option<u64>,
) -> Result<TaskDocumentDetail, String> {
    let task_dir = storage::find_task_dir(gcx, task_id).await?;
    get_task_document_from_dir(&task_dir, slug, version).await
}

pub async fn get_task_document_from_dir(
    task_dir: &Path,
    slug: &str,
    version: Option<u64>,
) -> Result<TaskDocumentDetail, String> {
    let documents_dir = task_dir.join(DOCUMENTS_DIR);
    require_document_subtree(&documents_dir, slug).await?;
    if version.is_none() && !document_path(&documents_dir, slug).exists() {
        return Err(format!("document `{}` does not exist", slug));
    }
    let document = get_document_at(&documents_dir, slug, version).await?;
    Ok(document_to_detail(document))
}

pub async fn create_task_document_for_api(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    request: CreateDocumentRequest,
) -> Result<TaskDocumentDetail, String> {
    let documents_dir = documents_dir_for_task(gcx.clone(), task_id).await?;
    let document = create_document_with_notification_at(
        &documents_dir,
        &request.slug,
        &request.name,
        &request.kind,
        &request.content,
        request.pinned.unwrap_or(false),
        request.relevant_cards.unwrap_or_default(),
        "user",
        Some((gcx, task_id.to_string(), request.slug.clone())),
    )
    .await?;
    Ok(document_to_detail(document))
}

#[cfg(test)]
pub async fn update_task_document_for_api(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    slug: &str,
    content: String,
    pinned: Option<bool>,
) -> Result<TaskDocumentDetail, String> {
    update_task_document_for_api_with_version(gcx, task_id, slug, content, pinned, None)
        .await
        .map_err(|e| e.to_string())
}

pub async fn update_task_document_for_api_with_version(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    slug: &str,
    content: String,
    pinned: Option<bool>,
    expected_version: Option<u64>,
) -> Result<TaskDocumentDetail, TaskDocumentUpdateError> {
    let documents_dir = storage::find_task_dir_for_mutation(gcx.clone(), task_id)
        .await?
        .join(DOCUMENTS_DIR);
    let document = replace_document_content_at(
        &documents_dir,
        slug,
        content,
        pinned,
        expected_version,
        Some((gcx, task_id.to_string(), slug.to_string())),
    )
    .await?;
    Ok(document_to_detail(document))
}

pub async fn append_task_document_for_api(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    slug: &str,
    section: String,
) -> Result<TaskDocumentDetail, TaskDocumentUpdateError> {
    let documents_dir = storage::find_task_dir_for_mutation(gcx.clone(), task_id)
        .await?
        .join(DOCUMENTS_DIR);
    let document = append_document_at(
        &documents_dir,
        slug,
        &section,
        Some((gcx, task_id.to_string(), slug.to_string())),
    )
    .await?;
    Ok(document_to_detail(document))
}

pub async fn delete_task_document_for_api(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    slug: &str,
) -> Result<(), String> {
    let documents_dir = documents_dir_for_task(gcx.clone(), task_id).await?;
    delete_document_at(
        &documents_dir,
        slug,
        Some((gcx, task_id.to_string(), slug.to_string())),
    )
    .await?;
    Ok(())
}

pub async fn pin_task_document_for_api(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    slug: &str,
    pinned: bool,
) -> Result<TaskDocumentDetail, TaskDocumentUpdateError> {
    let documents_dir = storage::find_task_dir_for_mutation(gcx.clone(), task_id)
        .await?
        .join(DOCUMENTS_DIR);
    let document = pin_document_at(
        &documents_dir,
        slug,
        pinned,
        Some((gcx, task_id.to_string(), slug.to_string())),
    )
    .await?;
    Ok(document_to_detail(document))
}

#[cfg(any(test, feature = "test-support"))]
pub async fn history_task_document_for_api(
    gcx: Arc<GlobalContext>,
    task_id: &str,
    slug: &str,
) -> Result<TaskDocumentHistoryResponse, String> {
    let task_dir = storage::find_task_dir(gcx, task_id).await?;
    history_task_document_from_dir(&task_dir, task_id, slug).await
}

async fn require_document_subtree(documents: &Path, slug: &str) -> Result<(), String> {
    validate_slug(slug)?;
    for dir in [
        documents.to_path_buf(),
        documents.join(HISTORY_DIR),
        deleted_dir(documents),
    ] {
        match fs::symlink_metadata(&dir).await {
            Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink() => {
                return Err("Unsafe task document directory".into())
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let path = document_path(documents, slug);
    if fs::symlink_metadata(&path).await.is_ok() {
        storage::require_regular_task_file(&path).await?;
    }
    let prefix = format!("{slug}__");
    for dir in [history_dir(documents), deleted_dir(documents)] {
        let mut entries = match fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|error| error.to_string())?
        {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".md"))
            {
                storage::require_regular_task_file(&entry.path()).await?;
            }
        }
    }
    Ok(())
}

pub async fn history_task_document_from_dir(
    task_dir: &Path,
    task_id: &str,
    slug: &str,
) -> Result<TaskDocumentHistoryResponse, String> {
    let documents_dir = task_dir.join(DOCUMENTS_DIR);
    require_document_subtree(&documents_dir, slug).await?;
    let items = history_document_at(&documents_dir, slug).await?;
    if !document_path(&documents_dir, slug).exists() && items.is_empty() {
        return Err(format!("document `{}` does not exist", slug));
    }
    let mut history = Vec::new();
    for item in &items {
        storage::require_regular_task_file(&item.path).await?;
        let document = read_document(&item.path).await?;
        let metadata = fs::metadata(&item.path)
            .await
            .map_err(|e| format!("failed to get file metadata: {}", e))?;
        history.push(TaskDocumentHistoryEntry {
            version: item.version,
            updated_at: item.updated_at.clone(),
            author_role: document.frontmatter.author_role,
            size_bytes: metadata.len(),
        });
    }
    Ok(TaskDocumentHistoryResponse {
        task_id: task_id.to_string(),
        slug: slug.to_string(),
        history,
    })
}

macro_rules! impl_new {
    ($tool:ident) => {
        impl $tool {
            pub fn new() -> Self {
                Self
            }
        }
    };
}

pub struct ToolDocList;
pub struct ToolDocGet;
pub struct ToolDocCreate;
pub struct ToolDocUpdate;
pub struct ToolDocAppend;
pub struct ToolDocDelete;
pub struct ToolDocPin;
pub struct ToolDocHistory;

impl_new!(ToolDocList);
impl_new!(ToolDocGet);
impl_new!(ToolDocCreate);
impl_new!(ToolDocUpdate);
impl_new!(ToolDocAppend);
impl_new!(ToolDocDelete);
impl_new!(ToolDocPin);
impl_new!(ToolDocHistory);

#[async_trait]
impl Tool for ToolDocList {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, _) = task_context(&ccx, args).await?;
        let documents_dir = documents_dir_for_task(gcx, &task_id).await?;
        let documents = list_documents_at(&documents_dir).await?;
        Ok((
            false,
            tool_message(tool_call_id, format_doc_list(&documents)),
        ))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_list".to_string(),
            display_name: "Task Documents List".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: true,
            description: "List task documents as a markdown table with slug, name, kind, pinned, version, and updated_at.".to_string(),
            input_schema: json_schema_from_params(&[("task_id", "string", "Task ID (optional if in task context)")], &[]),
            output_schema: None,
            annotations: None,
        }
    }
}

#[async_trait]
impl Tool for ToolDocGet {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, _) = task_context(&ccx, args).await?;
        let slug = string_arg(args, "slug")?;
        let version = optional_u64_arg(args, "version")?;
        let documents_dir = documents_dir_for_task(gcx, &task_id).await?;
        let document = get_document_at(&documents_dir, &slug, version).await?;
        Ok((
            false,
            tool_message(tool_call_id, format_document(&document)),
        ))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_get".to_string(),
            display_name: "Task Document Get".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: true,
            description: "Get the full markdown content of a task document. Latest version is returned unless version is provided.".to_string(),
            input_schema: json_schema_from_params(
                &[
                    ("slug", "string", "Document slug"),
                    ("task_id", "string", "Task ID (optional if in task context)"),
                    ("version", "number", "Historical version to retrieve"),
                ],
                &["slug"],
            ),
            output_schema: None,
            annotations: None,
        }
    }
}

#[async_trait]
impl Tool for ToolDocCreate {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, author_role) = task_context(&ccx, args).await?;
        let slug = string_arg(args, "slug")?;
        let name = string_arg(args, "name")?;
        let kind = string_arg(args, "kind")?;
        let content = string_arg(args, "content")?;
        let pinned = optional_bool_arg(args, "pinned")?.unwrap_or(true);
        let relevant_cards = optional_cards_arg(args, "relevant_cards")?;
        let documents_dir = documents_dir_for_task(gcx.clone(), &task_id).await?;
        let document = create_document_with_notification_at(
            &documents_dir,
            &slug,
            &name,
            &kind,
            &content,
            pinned,
            relevant_cards,
            &author_role,
            Some((gcx, task_id.clone(), slug.clone())),
        )
        .await?;
        Ok((
            false,
            tool_message(tool_call_id, format_document(&document)),
        ))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_create".to_string(),
            display_name: "Task Document Create".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: false,
            description: "Create a new task document. Fails if the slug already exists."
                .to_string(),
            input_schema: json_schema_from_params(
                &[
                    (
                        "slug",
                        "string",
                        "Document slug: alphanumeric, dash, underscore",
                    ),
                    ("name", "string", "Document display name"),
                    (
                        "kind",
                        "string",
                        "Document kind: plan, design, runbook, brief, postmortem, or spec",
                    ),
                    ("content", "string", "Markdown body content"),
                    (
                        "pinned",
                        "boolean",
                        "Whether the document should always inject; defaults to true",
                    ),
                    (
                        "relevant_cards",
                        "string",
                        "Comma-separated relevant card IDs",
                    ),
                    ("task_id", "string", "Task ID (optional if in task context)"),
                ],
                &["slug", "name", "kind", "content"],
            ),
            output_schema: None,
            annotations: None,
        }
    }
}

#[async_trait]
impl Tool for ToolDocUpdate {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, _) = task_context(&ccx, args).await?;
        let slug = string_arg(args, "slug")?;
        let content = string_arg(args, "content")?;
        let documents_dir = documents_dir_for_task(gcx.clone(), &task_id).await?;
        let document = update_document_at(
            &documents_dir,
            &slug,
            &content,
            Some((gcx, task_id.clone(), slug.clone())),
        )
        .await?;
        Ok((
            false,
            tool_message(tool_call_id, format_document(&document)),
        ))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_update".to_string(),
            display_name: "Task Document Update".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: false,
            description: "Replace a task document body, snapshotting the old version first."
                .to_string(),
            input_schema: json_schema_from_params(
                &[
                    ("slug", "string", "Document slug"),
                    ("content", "string", "New markdown body content"),
                    ("task_id", "string", "Task ID (optional if in task context)"),
                ],
                &["slug", "content"],
            ),
            output_schema: None,
            annotations: None,
        }
    }
}

#[async_trait]
impl Tool for ToolDocAppend {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, _) = task_context(&ccx, args).await?;
        let slug = string_arg(args, "slug")?;
        let section = string_arg(args, "section")?;
        let documents_dir = documents_dir_for_task(gcx.clone(), &task_id).await?;
        let document = append_document_at(
            &documents_dir,
            &slug,
            &section,
            Some((gcx, task_id.clone(), slug.clone())),
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok((
            false,
            tool_message(tool_call_id, format_document(&document)),
        ))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_append".to_string(),
            display_name: "Task Document Append".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: false,
            description: "Append a markdown section block to a task document.".to_string(),
            input_schema: json_schema_from_params(
                &[
                    ("slug", "string", "Document slug"),
                    ("section", "string", "Markdown section to append"),
                    ("task_id", "string", "Task ID (optional if in task context)"),
                ],
                &["slug", "section"],
            ),
            output_schema: None,
            annotations: None,
        }
    }
}

#[async_trait]
impl Tool for ToolDocDelete {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, _) = task_context(&ccx, args).await?;
        let slug = string_arg(args, "slug")?;
        let documents_dir = documents_dir_for_task(gcx.clone(), &task_id).await?;
        let deleted_path = delete_document_at(
            &documents_dir,
            &slug,
            Some((gcx, task_id.clone(), slug.clone())),
        )
        .await?;
        Ok((
            false,
            tool_message(
                tool_call_id,
                format!(
                    "Deleted document `{}`. Moved to {}",
                    slug,
                    deleted_path.display()
                ),
            ),
        ))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_delete".to_string(),
            display_name: "Task Document Delete".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: false,
            description: "Soft-delete a task document by moving it to document history."
                .to_string(),
            input_schema: json_schema_from_params(
                &[
                    ("slug", "string", "Document slug"),
                    ("task_id", "string", "Task ID (optional if in task context)"),
                ],
                &["slug"],
            ),
            output_schema: None,
            annotations: None,
        }
    }
}

#[async_trait]
impl Tool for ToolDocPin {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, _) = task_context(&ccx, args).await?;
        let slug = string_arg(args, "slug")?;
        let pinned = optional_bool_arg(args, "pinned")?
            .ok_or_else(|| "argument `pinned` is required".to_string())?;
        let documents_dir = documents_dir_for_task(gcx.clone(), &task_id).await?;
        let document = pin_document_at(
            &documents_dir,
            &slug,
            pinned,
            Some((gcx, task_id.clone(), slug.clone())),
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok((
            false,
            tool_message(tool_call_id, format_document(&document)),
        ))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_pin".to_string(),
            display_name: "Task Document Pin".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: false,
            description: "Toggle whether a task document is pinned for automatic injection."
                .to_string(),
            input_schema: json_schema_from_params(
                &[
                    ("slug", "string", "Document slug"),
                    ("pinned", "boolean", "Pinned state"),
                    ("task_id", "string", "Task ID (optional if in task context)"),
                ],
                &["slug", "pinned"],
            ),
            output_schema: None,
            annotations: None,
        }
    }
}

#[async_trait]
impl Tool for ToolDocHistory {
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, task_id, _) = task_context(&ccx, args).await?;
        let slug = string_arg(args, "slug")?;
        let documents_dir = documents_dir_for_task(gcx, &task_id).await?;
        let items = history_document_at(&documents_dir, &slug).await?;
        Ok((false, tool_message(tool_call_id, format_history(&items))))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "doc_history".to_string(),
            display_name: "Task Document History".to_string(),
            source: make_source(),
            experimental: false,
            allow_parallel: true,
            description: "List historical versions of a task document.".to_string(),
            input_schema: json_schema_from_params(
                &[
                    ("slug", "string", "Document slug"),
                    ("task_id", "string", "Task ID (optional if in task context)"),
                ],
                &["slug"],
            ),
            output_schema: None,
            annotations: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn temp_documents_dir() -> (TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let dir = dunce::canonicalize(temp.path())
            .unwrap()
            .join(".refact/tasks/task-1/documents");
        fs::create_dir_all(&dir).await.unwrap();
        (temp, dir)
    }

    #[test]
    fn slug_validation_accepts_alphanumeric_dash_underscore() {
        assert!(validate_slug("main-plan_1").is_ok());
        assert!(validate_slug("T-23").is_ok());
        assert!(validate_slug("").is_err());
        assert!(validate_slug("main plan").is_err());
        assert!(validate_slug("../plan").is_err());
        assert!(validate_slug("plan.md").is_err());
    }

    #[tokio::test]
    async fn update_creates_history_and_get_version_reads_historical_body() {
        let (_temp, dir) = temp_documents_dir().await;
        create_document_at(
            &dir,
            "spec",
            "Spec",
            "spec",
            "v1",
            true,
            Vec::new(),
            "planner",
        )
        .await
        .unwrap();
        update_document_at(&dir, "spec", "v2", None).await.unwrap();
        update_document_at(&dir, "spec", "v3", None).await.unwrap();

        let latest = get_document_at(&dir, "spec", None).await.unwrap();
        assert_eq!(latest.frontmatter.version, 3);
        assert_eq!(latest.content, "v3");

        let version_one = get_document_at(&dir, "spec", Some(1)).await.unwrap();
        assert_eq!(version_one.frontmatter.version, 1);
        assert_eq!(version_one.content, "v1");

        let history = history_document_at(&dir, "spec").await.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].version, 1);
        assert_eq!(history[1].version, 2);
    }

    #[tokio::test]
    async fn delete_moves_document_to_deleted_history() {
        let (_temp, dir) = temp_documents_dir().await;
        create_document_at(
            &dir,
            "postmortem",
            "Postmortem",
            "postmortem",
            "body",
            true,
            Vec::new(),
            "planner",
        )
        .await
        .unwrap();

        let deleted_path = delete_document_at(&dir, "postmortem", None).await.unwrap();
        assert!(!document_path(&dir, "postmortem").exists());
        assert!(deleted_path.exists());
        assert!(deleted_path.starts_with(deleted_dir(&dir)));
        assert!(get_document_at(&dir, "postmortem", None).await.is_err());

        let history = history_document_at(&dir, "postmortem").await.unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0].deleted);
        assert_eq!(history[0].version, 1);
    }

    use crate::tasks::{
        storage,
        types::{TaskMeta, TaskStatus},
    };

    async fn setup_task_gcx(task_id: &str) -> (TempDir, Arc<GlobalContext>) {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];
        let task_dir = temp.path().join(".refact/tasks").join(task_id);
        fs::create_dir_all(&task_dir).await.unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let meta = TaskMeta {
            schema_version: 1,
            id: task_id.to_string(),
            name: task_id.to_string(),
            status: TaskStatus::Planning,
            created_at: now.clone(),
            updated_at: now,
            cards_total: 0,
            cards_done: 0,
            cards_failed: 0,
            agents_active: 0,
            base_branch: None,
            base_commit: None,
            default_agent_model: None,
            is_name_generated: false,
            last_agents_summary_at: None,
            planner_session_state: None,
            created_by: None,
        };
        storage::save_task_meta(gcx.clone(), task_id, &meta)
            .await
            .unwrap();
        (temp, gcx)
    }

    #[tokio::test]
    async fn create_task_document_for_api_rejects_duplicate_slug() {
        let (_temp, gcx) = setup_task_gcx("task-docs-dup").await;
        let tid = "task-docs-dup";
        create_task_document_for_api(
            gcx.clone(),
            tid,
            CreateDocumentRequest {
                slug: "dup".to_string(),
                name: "Dup".to_string(),
                kind: "spec".to_string(),
                content: "first".to_string(),
                pinned: None,
                relevant_cards: None,
            },
        )
        .await
        .unwrap();
        let err = create_task_document_for_api(
            gcx,
            tid,
            CreateDocumentRequest {
                slug: "dup".to_string(),
                name: "Dup Again".to_string(),
                kind: "spec".to_string(),
                content: "second".to_string(),
                pinned: None,
                relevant_cards: None,
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("already exists"), "error was: {}", err);
    }

    #[tokio::test]
    async fn update_task_document_for_api_updates_content_and_pin_in_one_version() {
        let (_temp, gcx) = setup_task_gcx("task-docs-update-pin").await;
        let tid = "task-docs-update-pin";
        create_task_document_for_api(
            gcx.clone(),
            tid,
            CreateDocumentRequest {
                slug: "combined".to_string(),
                name: "Combined".to_string(),
                kind: "plan".to_string(),
                content: "v1".to_string(),
                pinned: Some(true),
                relevant_cards: None,
            },
        )
        .await
        .unwrap();

        let updated = update_task_document_for_api_with_version(
            gcx.clone(),
            tid,
            "combined",
            "v2".to_string(),
            Some(false),
            Some(1),
        )
        .await
        .unwrap();

        assert_eq!(updated.version, 2);
        assert_eq!(updated.content, "v2");
        assert!(!updated.pinned);
        let hist = history_task_document_for_api(gcx.clone(), tid, "combined")
            .await
            .unwrap();
        assert_eq!(hist.history.len(), 1);
        assert_eq!(hist.history[0].version, 1);

        let dir = documents_dir_for_task(gcx.clone(), tid).await.unwrap();
        let before = fs::read(document_path(&dir, "combined")).await.unwrap();
        let history_before = history_document_at(&dir, "combined").await.unwrap();
        let mut events = gcx.task_events_tx.as_ref().unwrap().subscribe();
        let sequence = gcx.task_events_seq.as_ref().unwrap();
        let sequence_before = sequence.load(std::sync::atomic::Ordering::SeqCst);
        let conflict = update_task_document_for_api_with_version(
            gcx.clone(),
            tid,
            "combined",
            "v2".to_string(),
            Some(false),
            Some(1),
        )
        .await
        .unwrap_err();
        assert_eq!(
            conflict,
            TaskDocumentUpdateError::VersionConflict {
                expected_version: 1,
                actual_version: 2,
            }
        );
        assert_eq!(
            fs::read(document_path(&dir, "combined")).await.unwrap(),
            before
        );
        assert_eq!(
            history_document_at(&dir, "combined").await.unwrap(),
            history_before
        );
        assert_eq!(
            sequence.load(std::sync::atomic::Ordering::SeqCst),
            sequence_before
        );
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));

        let unchanged = update_task_document_for_api(
            gcx.clone(),
            tid,
            "combined",
            "v2".to_string(),
            Some(false),
        )
        .await
        .unwrap();

        assert_eq!(unchanged.version, 2);
        let hist = history_task_document_for_api(gcx, tid, "combined")
            .await
            .unwrap();
        assert_eq!(hist.history.len(), 1);
    }
}
