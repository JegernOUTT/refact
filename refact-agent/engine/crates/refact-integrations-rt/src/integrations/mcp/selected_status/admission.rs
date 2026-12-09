use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::app_state::AppState;
use refact_buddy_core::operator_types::project_identity;
use crate::integrations::browser_runtime::project_browser::pinned_project_scope;

use super::{body::SelectedStatusBody, SelectedStatusLease, StatusUnavailable};

const MAX_SELECTED_BODIES: usize = 8;
const LOCK_BUDGET: Duration = Duration::from_millis(100);

static ADMISSION: LazyLock<StatusBodyAdmission> =
    LazyLock::new(|| StatusBodyAdmission::new(MAX_SELECTED_BODIES, LOCK_BUDGET));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AdmissionError {
    NotManagedMember,
    Session(StatusUnavailable),
}

/// A pathname membership result only: not caller authorization, file provenance, or a public grant.
struct ManagedProjectPathMembership<'a> {
    exact_registry_key: &'a str,
}

impl<'a> ManagedProjectPathMembership<'a> {
    fn check(app: &AppState, expected_project_id: &str, exact_path: &'a str) -> Option<Self> {
        let pin = pinned_project_scope(app)?.ok()?;
        let root = pin.source_root();
        if expected_project_id != app.gcx.cmdline.project_id.as_str()
            || project_identity(root).ok()?.project_id != expected_project_id
        {
            return None;
        }

        let name = Path::new(exact_path).file_name()?.to_str()?;
        let instance = name.strip_prefix("mcp_")?.strip_suffix(".yaml")?;
        // Keep legacy mcp_<name> as well as explicit transports, but not the UI template.
        if matches!(instance, "" | "TEMPLATE" | "http_" | "sse_" | "stdio_") {
            return None;
        }
        let config_dir = root.join(".refact");
        let integrations_dir = config_dir.join("integrations.d");
        let child = integrations_dir.join(name);
        // Path equality alone treats e.g. embedded `.` and repeated separators as equal.
        if child.to_str() != Some(exact_path)
            || !std::fs::symlink_metadata(&config_dir)
                .ok()?
                .file_type()
                .is_dir()
            || !std::fs::symlink_metadata(&integrations_dir)
                .ok()?
                .file_type()
                .is_dir()
            || !std::fs::symlink_metadata(&child)
                .ok()?
                .file_type()
                .is_file()
            || dunce::canonicalize(&child).ok()?.to_str() != Some(exact_path)
        {
            return None;
        }
        Some(Self {
            exact_registry_key: exact_path,
        })
    }
}

/// Private fixture/worker seam. No transport or caller authority is established here.
pub(super) async fn open_managed_project_status(
    app: &AppState,
    expected_project_id: &str,
    exact_path: &str,
) -> Result<SelectedStatusBody, AdmissionError> {
    ADMISSION.open(app, expected_project_id, exact_path).await
}

struct StatusBodyAdmission {
    slots: Arc<Semaphore>,
    lock_budget: Duration,
}

impl StatusBodyAdmission {
    fn new(capacity: usize, lock_budget: Duration) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(capacity)),
            lock_budget,
        }
    }

    async fn open(
        &self,
        app: &AppState,
        expected_project_id: &str,
        exact_path: &str,
    ) -> Result<SelectedStatusBody, AdmissionError> {
        let busy = AdmissionError::Session(StatusUnavailable::Busy);
        let permit = self.slots.clone().try_acquire_owned().map_err(|_| busy)?;
        let member = ManagedProjectPathMembership::check(app, expected_project_id, exact_path)
            .ok_or(AdmissionError::NotManagedMember)?;
        let lease = timeout(
            self.lock_budget,
            SelectedStatusLease::bind(
                &app.integrations.integration_sessions,
                member.exact_registry_key,
            ),
        )
        .await
        .map_err(|_| busy)?
        .map_err(AdmissionError::Session)?;
        Ok(SelectedStatusBody::new(lease, permit, self.lock_budget))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{PathBuf, MAIN_SEPARATOR};

    use hyper::body::HttpBody;

    use crate::integrations::mcp::session_mcp::{MCPConnectionStatus, SessionMCP};

    use super::super::SessionSlot;
    use super::*;

    const CONFIG: &str = "mcp_http_fixture.yaml";
    const BUSY: AdmissionError = AdmissionError::Session(StatusUnavailable::Busy);
    const STALE: AdmissionError = AdmissionError::Session(StatusUnavailable::Stale);
    const NOT_MEMBER: AdmissionError = AdmissionError::NotManagedMember;

    fn write_config(root: &Path, name: &str) -> PathBuf {
        let path = root.join(".refact").join("integrations.d").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Membership is independent of YAML contents and whether they could start an MCP.
        std::fs::write(&path, b"\xff invalid YAML [").unwrap();
        path
    }

    fn canonical(dir: &tempfile::TempDir) -> PathBuf {
        dunce::canonicalize(dir.path()).unwrap()
    }

    fn key(path: &Path) -> String {
        path.to_str().unwrap().to_owned()
    }

    async fn app(root: &Path, worker_id: &str, editor_root: &Path, managed: bool) -> AppState {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        let gs = Arc::get_mut(&mut gcx).unwrap();
        gs.cmdline.workspace_folder = root.to_str().unwrap().to_owned();
        gs.cmdline.project_id = worker_id.to_owned();
        if managed {
            gs.cmdline.daemon_endpoint = "fixture-no-transport".into();
        }
        *gs.documents_state.workspace_folders.lock().unwrap() = vec![editor_root.to_path_buf()];
        *gs.documents_state.workspace_project_root.lock().unwrap() =
            Some(editor_root.to_path_buf());
        AppState::from_gcx(gcx).await
    }

    async fn install(app: &AppState, key: &str, session: SessionMCP) -> Arc<SessionSlot> {
        let owner: Arc<SessionSlot> = Arc::new(tokio::sync::Mutex::new(Box::new(session)));
        app.integrations
            .integration_sessions
            .lock()
            .await
            .insert(key.to_owned(), owner.clone());
        owner
    }

    #[tokio::test]
    async fn exact_pinned_path_reaches_body_but_editor_alias_and_other_scopes_do_not() {
        let (dir, editor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (root, editor_root) = (canonical(&dir), canonical(&editor));
        let id = project_identity(&root).unwrap().project_id;
        let app = app(&root, &id, &editor_root, true).await;
        let selected = write_config(&root, CONFIG);
        let selected = selected.to_str().unwrap();
        install(
            &app,
            selected,
            SessionMCP::native(selected, serde_json::Value::Null),
        )
        .await;
        let mut body = open_managed_project_status(&app, &id, selected)
            .await
            .unwrap();
        assert_eq!(
            body.data().await.unwrap().unwrap().as_ref(),
            b"event: status\ndata: {\"connection\":\"connecting\",\"auth\":\"not_applicable\"}\n\n"
        );
        drop(body);

        let other = write_config(&editor_root, CONFIG);
        let global = editor_root
            .join(".config")
            .join("refact")
            .join("integrations.d")
            .join(CONFIG);
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(&global, b"").unwrap();
        let parent = Path::new(selected).parent().unwrap().to_str().unwrap();
        let directory = format!("{parent}{MAIN_SEPARATOR}mcp_directory.yaml");
        std::fs::create_dir(&directory).unwrap();
        for candidate in [
            CONFIG.to_owned(),
            format!("{parent}{MAIN_SEPARATOR}.{MAIN_SEPARATOR}{CONFIG}"),
            format!("{parent}{MAIN_SEPARATOR}{MAIN_SEPARATOR}{CONFIG}"),
            format!(
                "{parent}{MAIN_SEPARATOR}..{MAIN_SEPARATOR}integrations.d{MAIN_SEPARATOR}{CONFIG}"
            ),
            format!("{selected}{MAIN_SEPARATOR}"),
            key(&other),
            key(&global),
            key(&write_config(&root, "nested/mcp_http_fixture.yaml")),
            key(&write_config(&root, "service_fixture.yaml")),
            key(&write_config(&root, "mcp_fixture.yml")),
            key(&write_config(&root, "mcp_TEMPLATE.yaml")),
            directory,
            format!("{parent}{MAIN_SEPARATOR}mcp_missing.yaml"),
        ] {
            assert_eq!(
                open_managed_project_status(&app, &id, &candidate)
                    .await
                    .err(),
                Some(NOT_MEMBER),
                "accepted non-member {candidate:?}"
            );
        }
        let foreign_id = project_identity(&editor_root).unwrap().project_id;
        for bad_id in [foreign_id.as_str(), &id[..16], ""] {
            assert_eq!(
                open_managed_project_status(&app, bad_id, selected)
                    .await
                    .err(),
                Some(NOT_MEMBER)
            );
        }
    }

    #[tokio::test]
    async fn absent_invalid_and_incoherent_daemon_pins_refuse_without_editor_fallback() {
        let (dir, editor) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (root, editor_root) = (canonical(&dir), canonical(&editor));
        let id = project_identity(&root).unwrap().project_id;
        let selected = write_config(&root, CONFIG);
        let selected = selected.to_str().unwrap();

        let invalid_pin = root.join("gone");
        for (pin, managed) in [(&root, false), (&invalid_pin, true), (&editor_root, true)] {
            let app = app(pin, &id, &root, managed).await;
            install(
                &app,
                selected,
                SessionMCP::native(selected, serde_json::Value::Null),
            )
            .await;
            assert_eq!(
                open_managed_project_status(&app, &id, selected).await.err(),
                Some(NOT_MEMBER)
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_at_every_component_below_pin_refuse_even_with_native_entry() {
        use std::os::unix::fs::symlink;

        for replaced in [
            ".refact",
            ".refact/integrations.d",
            ".refact/integrations.d/mcp_http_fixture.yaml",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = canonical(&dir);
            let selected = write_config(&root, CONFIG);
            let id = project_identity(&root).unwrap().project_id;
            let app = app(&root, &id, &root, true).await;
            let moved = root.join("symlink-target");
            let replaced = root.join(replaced);
            std::fs::rename(&replaced, &moved).unwrap();
            symlink(&moved, &replaced).unwrap();
            assert!(selected.is_file());
            let selected = selected.to_str().unwrap();
            install(
                &app,
                selected,
                SessionMCP::native(selected, serde_json::Value::Null),
            )
            .await;
            assert_eq!(
                open_managed_project_status(&app, &id, selected).await.err(),
                Some(NOT_MEMBER)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reservation_covers_pending_admission_and_body_until_cancel_drop_or_end() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonical(&dir);
        let id = project_identity(&root).unwrap().project_id;
        let selected = write_config(&root, CONFIG);
        let key = selected.to_str().unwrap();
        let app = app(&root, &id, &root, true).await;
        let admission = StatusBodyAdmission::new(1, LOCK_BUDGET);
        assert_eq!(admission.open(&app, &id, key).await.err(), Some(STALE));
        let mut operator = SessionMCP::detached(key);
        operator.launched_cfg = serde_json::json!({"operator_tools": ["read"]});
        operator.connection_status = MCPConnectionStatus::Connected;
        install(&app, key, operator).await;
        assert_eq!(admission.open(&app, &id, key).await.err(), Some(STALE));
        let owner = install(&app, key, SessionMCP::native(key, serde_json::Value::Null)).await;

        let registry = app.integrations.integration_sessions.lock().await;
        let mut pending = Box::pin(admission.open(&app, &id, key));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        assert_eq!(admission.open(&app, &id, key).await.err(), Some(BUSY));
        tokio::time::advance(LOCK_BUDGET + Duration::from_millis(1)).await;
        assert_eq!(pending.await.err(), Some(BUSY));
        drop(registry);

        let owner_lock = owner.lock().await;
        let mut pending = Box::pin(admission.open(&app, &id, key));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        assert_eq!(admission.open(&app, &id, key).await.err(), Some(BUSY));
        drop(pending);
        drop(owner_lock);

        let mut body = admission.open(&app, &id, key).await.unwrap();
        assert_eq!(admission.open(&app, &id, key).await.err(), Some(BUSY));
        assert!(body.data().await.unwrap().is_ok());
        assert!(futures::poll!(body.data()).is_pending());
        drop(body);

        let mut body = admission.open(&app, &id, key).await.unwrap();
        let owner_lock = owner.lock().await;
        let strong_count = Arc::strong_count(&owner);
        assert!(futures::poll!(body.data()).is_pending());
        assert_eq!(Arc::strong_count(&owner), strong_count + 1);
        drop(body);
        assert_eq!(Arc::strong_count(&owner), strong_count);
        drop(owner_lock);

        let mut body = admission.open(&app, &id, key).await.unwrap();
        let owner_lock = owner.lock().await;
        assert!(futures::poll!(body.data()).is_pending());
        tokio::time::advance(LOCK_BUDGET + Duration::from_millis(1)).await;
        assert_eq!(body.data().await, Some(Err(StatusUnavailable::Busy)));
        assert!(body.data().await.is_none());
        drop(owner_lock);
        assert!(admission.open(&app, &id, key).await.is_ok());
    }
}
