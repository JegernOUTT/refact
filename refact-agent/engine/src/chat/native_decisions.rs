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

pub fn same_native_project_root(source: &std::path::Path, root: &std::path::Path) -> bool {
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

pub fn native_engine_identity() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub fn source_version(session: &ChatSession, root: &str) -> String {
    let source = serde_json::json!([
        root,
        native_engine_identity(),
        session.chat_id,
        session.created_at,
        session.runtime.state,
        session.runtime.paused,
        session.runtime.pause_reasons,
        // A call asked about again keeps its id and reasons; the ask itself is new.
        session.tool_pause_epoch,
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

pub fn validate_native_approval(
    session: &ChatSession,
    root: &str,
    engine_identity: &str,
    version: &str,
) -> Result<(), String> {
    if crate::coordination::scope::session_source_root(session)
        .is_none_or(|source| !same_native_project_root(&source, std::path::Path::new(root)))
        || session.closed
        || engine_identity != native_engine_identity()
        || version != source_version(session, root)
    {
        return Err("Native approval source changed; refresh before responding".into());
    }
    Ok(())
}

pub fn request_identity(session: &ChatSession, target: &str) -> String {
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

pub async fn decision_root(app: &AppState) -> Result<String, ScratchError> {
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
    let root = canonical_project_root(&root).await.map_err(|_| {
        ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Native project root is unavailable".into(),
        )
    })?;
    Ok(root.to_string_lossy().into_owned())
}

/// `path` canonicalized the way project roots are published and compared: on Windows without the
/// verbatim `\\?\` prefix `std::fs::canonicalize` adds (`dunce::simplified`), which no client,
/// workspace folder or session root spells; elsewhere exactly `std::fs::canonicalize`.
pub(crate) async fn canonical_project_root(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = tokio::fs::canonicalize(path).await?;
    Ok(dunce::simplified(&canonical).to_path_buf())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuddyRootScope {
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

pub fn bound_project_root(buddy_root: &Path, workspace_roots: &[PathBuf]) -> BuddyRootScope {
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

pub async fn buddy_root_scope(app: &AppState) -> BuddyRootScope {
    let Some(buddy_root) = crate::wiring::buddy::service_project_root(&app.gcx).await else {
        return BuddyRootScope::NoService;
    };
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    bound_project_root(&buddy_root, &roots)
}

/// The operator identity of a request that carries the worker's daemon credential (moved from
/// `buddy::operator_runtime`).
pub fn authenticated_operator_request(
    app: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<refact_buddy_core::operator_types::NativeSourceIdentity, String> {
    let expected = app
        .gcx
        .cmdline
        .daemon_auth_token
        .as_deref()
        .filter(|token| !token.is_empty())
        .ok_or("Authenticated operator transport is unavailable")?;
    let actual = crate::host::auth_tokens::bearer_token_from_headers(headers)
        .ok_or("Operator authorization required")?;
    if !crate::host::auth_tokens::token_matches(actual, expected) {
        return Err("Operator authorization required".into());
    }
    Ok(authenticated_operator_identity())
}

pub fn authenticated_operator_identity() -> refact_buddy_core::operator_types::NativeSourceIdentity
{
    refact_buddy_core::operator_types::NativeSourceIdentity {
        source_kind: refact_buddy_core::operator_types::NativeSourceKind::External,
        source_id: "authenticated-user".into(),
        source_version: "operator-http-v1".into(),
    }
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

    #[tokio::test]
    async fn project_roots_are_published_in_the_spelling_workspace_roots_use() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap().join("project");
        std::fs::create_dir_all(root.join("module")).unwrap();
        let canonical = canonical_project_root(&root.join("module").join(".."))
            .await
            .unwrap();
        assert_eq!(canonical, root);
        assert!(
            !canonical.to_string_lossy().starts_with(r"\\?\"),
            "{canonical:?}"
        );
        assert!(canonical_project_root(&root.join("missing")).await.is_err());
    }

    /// Windows' `std::fs::canonicalize` answers with a verbatim `\\?\C:\...` path; a published root
    /// must not carry that prefix, which clients and workspace roots never spell.
    #[cfg(windows)]
    #[tokio::test]
    async fn verbatim_windows_roots_lose_their_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let plain = dunce::canonicalize(temp.path()).unwrap();
        let verbatim = PathBuf::from(format!(r"\\?\{}", plain.display()));
        assert_eq!(canonical_project_root(&verbatim).await.unwrap(), plain);
        assert_eq!(canonical_project_root(&plain).await.unwrap(), plain);
    }
}
