use std::{path::PathBuf, time::Instant};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::app_state::AppState;

// The ticket store is pure and chat admission (core) reads it, so it lives in refact-apps-core.
pub use refact_apps_core::context::*;

const PREVIEW_CHARS: usize = 280;

/// Explicit app bundle and state files.
pub async fn known_privacy_paths(
    runtime: &super::AppRuntime,
    app_id: Uuid,
    binding_id: Option<Uuid>,
) -> Result<Vec<PathBuf>, String> {
    let record = runtime.store.get_by_id(app_id).await?;
    let bundle = runtime.store.published(&record.slug).await?;
    let dir = runtime.root.join(".refact/apps").join(&record.slug);
    let mut paths: Vec<PathBuf> = record
        .files
        .iter()
        .chain(bundle.files.keys())
        .map(|f| dir.join(f))
        .collect();
    let scope = binding_id
        .map(|binding_id| refact_apps_core::DatasetScope::Binding {
            binding_id,
        })
        .unwrap_or(refact_apps_core::DatasetScope::Standalone);
    for dataset in &bundle.manifest.datasets {
        paths.push(
            dir.join(".local")
                .join(refact_apps_core::dataset_document_path(
                    &scope,
                    &dataset.dataset_id,
                )?),
        );
    }
    paths.push(dir.join(".local/state/shared.json"));
    paths.push(dir.join(".local/state/standalone.json"));
    if let Some(binding_id) = binding_id {
        paths.push(dir.join(format!(".local/state/binding-{binding_id}.json")));
    }
    Ok(paths)
}

/// Diagnostics/events can include every binding of an app, not merely a state
/// operation's explicit scope. Resolve declared paths before reading runtime data.
pub async fn bound_privacy_paths(
    app: &AppState,
    runtime: &super::AppRuntime,
    chat_id: &str,
    only_app: Option<Uuid>,
) -> Result<Vec<PathBuf>, String> {
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or("caller unavailable")?;
    let bindings = {
        let session = session.lock().await;
        let workspace = session
            .thread
            .app_workspace
            .as_ref()
            .and_then(|w| w.supported())
            .ok_or("caller has no supported app workspace")?;
        workspace.validate()?;
        workspace
            .bindings
            .iter()
            .filter(|b| only_app.is_none_or(|id| id == b.app_id))
            .map(|b| (b.app_id, b.binding_id))
            .collect::<Vec<_>>()
    };
    let mut records = Vec::new();
    for (app_id, binding_id) in bindings {
        for record in known_privacy_paths(runtime, app_id, Some(binding_id)).await? {
            if !records.contains(&record) {
                records.push(record);
            }
        }
    }
    Ok(records)
}

pub async fn stage(
    app: &AppState,
    runtime: &super::AppRuntime,
    view_id: Uuid,
    view: &super::views::View,
    text: String,
    label: Option<String>,
) -> Result<Value, String> {
    let (Some(chat_id), Some(binding_id)) = (view.chat_id.clone(), view.binding_id) else {
        return Err("app context requires a chat-bound view".into());
    };
    if text.trim().is_empty() {
        return Err("app context text is empty".into());
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err("app context text exceeds limit".into());
    }
    super::validate_binding(app, runtime, view.app_id, Some(&chat_id), Some(binding_id)).await?;
    let record = runtime.store.get_by_id(view.app_id).await?;
    if runtime.store.published(&record.slug).await?.revision != view.revision {
        return Err("app revision changed; reload the view".into());
    }
    let records = known_privacy_paths(runtime, view.app_id, Some(binding_id)).await?;
    let label = sanitize_label(label);
    let captured_at = chrono::Utc::now().to_rfc3339();
    let preview: String = text.chars().take(PREVIEW_CHARS).collect();
    let source_count = records.len();
    let context_id = store().insert(
        Ticket {
            app_id: view.app_id,
            view_id,
            chat_id,
            binding_id,
            revision: view.revision.clone(),
            label: label.clone(),
            text: text.clone(),
            captured_at: captured_at.clone(),
        },
        Instant::now(),
    )?;
    Ok(json!({
        "context_id": context_id,
        "label": label,
        "preview": preview,
        "text": text,
        "captured_at": captured_at,
        "expires_in_ms": TTL.as_millis() as u64,
        "app_id": view.app_id,
        "binding_id": binding_id,
        "revision": view.revision,
        "source_count": source_count,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn diagnostics_provenance_includes_exact_binding_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        let app = AppState::from_gcx(gcx).await;
        let runtime = super::super::runtime(&app, &super::super::Caller::Host)
            .await
            .unwrap();
        let record = runtime
            .store
            .create("provenance", "Provenance")
            .await
            .unwrap();
        runtime
            .store
            .publish("provenance", &record.revision)
            .await
            .unwrap();
        let binding = Uuid::new_v4();
        let records = known_privacy_paths(&runtime, record.manifest.app_id, Some(binding))
            .await
            .unwrap();
        let suffix = format!(".local/state/binding-{binding}.json");
        assert!(
            records.iter().any(|record| record.ends_with(&suffix)),
            "binding state omitted from diagnostic/event provenance"
        );
        crate::apps::runtimes(&app.gcx).shutdown().await;
    }
}
