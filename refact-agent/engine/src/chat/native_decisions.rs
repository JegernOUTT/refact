//! Identity, validation and project-root helpers for native (engine-side) decisions and
//! approvals that Buddy's desk answers (moved from `http::routers::v1::buddy_decisions` and
//! `http::routers::v1::buddy_native_approvals`; the snapshot builders and handlers stay there),
//! plus Buddy's bound project-root scope (moved from `buddy::operator_runtime`).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use hyper::StatusCode;
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use crate::custom_error::ScratchError;

pub(crate) fn same_native_project_root(source: &std::path::Path, root: &std::path::Path) -> bool {
    let (Ok(source), Ok(root)) = (std::fs::canonicalize(source), std::fs::canonicalize(root))
    else {
        return false;
    };
    if !std::fs::metadata(&source).is_ok_and(|metadata| metadata.is_dir())
        || !std::fs::metadata(&root).is_ok_and(|metadata| metadata.is_dir())
    {
        return false;
    }
    dunce::simplified(&source) == dunce::simplified(&root)
}

pub(crate) fn native_engine_identity() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub(crate) fn source_version(session: &ChatSession, root: &str) -> String {
    let source = serde_json::json!([
        root,
        native_engine_identity(),
        session.chat_id,
        session.created_at,
        session.runtime.state,
        session.runtime.paused,
        session.runtime.pause_reasons,
        session.runtime.accepted_tool_ids,
        session.runtime.paused_message_index,
        session
            .pending_browser_message
            .as_ref()
            .map(|p| &p.pending_message_id),
        session.closed,
        format!(
            "{:?}",
            session
                .confirmation_paused_at
                .as_ref()
                .map(|(instant, _)| instant)
        ),
        session
            .messages
            .iter()
            .filter(|message| message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| session
                    .runtime
                    .pause_reasons
                    .iter()
                    .any(|reason| reason.tool_call_id == call.id))))
            .map(|message| (&message.message_id, &message.tool_calls))
            .collect::<Vec<_>>()
    ]);
    format!("{:x}", Sha256::digest(source.to_string().as_bytes()))
}

pub(crate) fn validate_native_approval(
    session: &ChatSession,
    root: &str,
    engine_identity: &str,
    version: &str,
) -> Result<(), String> {
    if crate::coordination::scope::session_source_root(session).is_none_or(|source| {
        !same_native_project_root(&source, std::path::Path::new(root))
    }) || session.closed
        || engine_identity != native_engine_identity()
        || version != source_version(session, root)
    {
        return Err("Native approval source changed; refresh before responding".into());
    }
    Ok(())
}

pub(crate) fn request_identity(session: &ChatSession, target: &str) -> String {
    crate::chat::decision_receipts::digest(&serde_json::json!([
        session.chat_id,
        session.created_at,
        target,
        session
            .messages
            .iter()
            .flat_map(|m| m
                .tool_calls
                .iter()
                .flatten()
                .filter(|call| call.id == target)
                .map(move |call| (&m.message_id, call)))
            .collect::<Vec<_>>()
    ]))
}

pub(crate) async fn decision_root(app: &AppState) -> Result<String, ScratchError> {
    let root = match buddy_root_scope(app).await {
        BuddyRootScope::Bound(root) => root,
        BuddyRootScope::Detached(_) => {
            return Err(ScratchError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Buddy's project is no longer open in this workspace".into(),
            ))
        }
        BuddyRootScope::NoWorkspace | BuddyRootScope::NoService => {
            let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
            if roots.len() != 1 {
                return Err(ScratchError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "native question aggregation requires one unambiguous project root".into(),
                ));
            }
            roots[0].clone()
        }
    };
    let root = tokio::fs::canonicalize(&root).await.map_err(|_| {
        ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Native project root is unavailable".into(),
        )
    })?;
    Ok(root.to_string_lossy().into_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BuddyRootScope {
    NoService,
    NoWorkspace,
    Detached(PathBuf),
    Bound(PathBuf),
}

fn canonical_dir(path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    canonical
        .is_dir()
        .then(|| dunce::simplified(&canonical).to_path_buf())
}

pub(crate) fn bound_project_root(buddy_root: &Path, workspace_roots: &[PathBuf]) -> BuddyRootScope {
    if workspace_roots.is_empty() {
        return BuddyRootScope::NoWorkspace;
    }
    let Some(canonical) = canonical_dir(buddy_root) else {
        return BuddyRootScope::Detached(buddy_root.to_path_buf());
    };
    if workspace_roots
        .iter()
        .any(|root| canonical_dir(root).as_deref() == Some(canonical.as_path()))
    {
        BuddyRootScope::Bound(buddy_root.to_path_buf())
    } else {
        BuddyRootScope::Detached(buddy_root.to_path_buf())
    }
}

pub(crate) async fn buddy_root_scope(app: &AppState) -> BuddyRootScope {
    let buddy_root = {
        let buddy = app.buddy.buddy.lock().await;
        match buddy.as_ref() {
            Some(service) => service.project_root.clone(),
            None => return BuddyRootScope::NoService,
        }
    };
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    bound_project_root(&buddy_root, &roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_root_requires_canonical_equality_with_a_workspace_root() {
        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let root = base.join("project");
        let nested = root.join("module");
        let sibling = base.join("sibling");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        assert_eq!(
            bound_project_root(&root, &[sibling.clone(), root.clone()]),
            BuddyRootScope::Bound(root.clone())
        );
        assert_eq!(
            bound_project_root(&root, &[root.join(".")]),
            BuddyRootScope::Bound(root.clone())
        );
        assert_eq!(
            bound_project_root(&root, &[nested.clone(), sibling.clone()]),
            BuddyRootScope::Detached(root.clone())
        );
        assert_eq!(
            bound_project_root(&nested, &[root.clone()]),
            BuddyRootScope::Detached(nested.clone())
        );
        assert_eq!(bound_project_root(&root, &[]), BuddyRootScope::NoWorkspace);
        let missing = base.join("missing");
        assert_eq!(
            bound_project_root(&missing, &[missing.clone()]),
            BuddyRootScope::Detached(missing.clone())
        );
        #[cfg(unix)]
        {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            assert_eq!(
                bound_project_root(&root, &[alias.clone()]),
                BuddyRootScope::Bound(root.clone())
            );
        }
    }
}
