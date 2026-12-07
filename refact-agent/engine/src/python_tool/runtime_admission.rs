use crate::app_state::AppState;
use crate::worktrees::scope::ExecutionScope;
use crate::yaml_configs::mode_scope::provider_scope_binding;
use refact_chat_api::ThreadParams;

pub(crate) async fn require_provider_runtime(
    app: &AppState,
    thread: &ThreadParams,
    supports_tools: bool,
) -> Result<(), String> {
    require_provider_runtime_in_scope(app, thread, supports_tools, None).await
}

pub(crate) async fn require_provider_runtime_in_scope(
    app: &AppState,
    thread: &ThreadParams,
    supports_tools: bool,
    scope: Option<ExecutionScope>,
) -> Result<(), String> {
    if !supports_tools {
        return Ok(());
    }
    let (root, _) = python_execution_project(app, thread, scope).await?;
    let settings = crate::runtime_settings::coordination_for_project(&root).await?;
    app.python_tool
        .registry
        .require_worker_ready(&thread.id, &root, settings.python_max_memory_bytes)
        .await
}

pub(crate) async fn python_execution_project(
    app: &AppState,
    thread: &ThreadParams,
    execution_scope: Option<ExecutionScope>,
) -> Result<(std::path::PathBuf, Vec<std::path::PathBuf>), String> {
    use crate::files_correction::{canonicalize_normalized_path, get_project_dirs};
    use crate::yaml_configs::mode_scope::CHAT_SCOPE_UNAVAILABLE;
    const NO_PROJECT: &str = "Open a project before starting a tool-capable chat.";
    let folders = get_project_dirs(app.gcx.clone()).await;
    if folders.is_empty() {
        return Err(NO_PROJECT.into());
    }
    let binding =
        provider_scope_binding(&app.gcx, thread).map_err(|()| CHAT_SCOPE_UNAVAILABLE.to_owned())?;
    let worktree = execution_scope.or_else(|| {
        binding
            .as_ref()
            .and_then(|b| b.worktree.as_ref())
            .map(ExecutionScope::from_worktree)
    });
    let (project, root, visible) = if let Some(scope) = worktree {
        scope.ensure_active_root()?;
        (
            scope.source_workspace_root().to_owned(),
            scope.effective_root().to_owned(),
            scope.effective_project_dirs(),
        )
    } else {
        let project = binding
            .and_then(|b| b.resolve(&app.gcx).root().map(ToOwned::to_owned))
            .ok_or(NO_PROJECT)?;
        (project.clone(), project, folders.clone())
    };
    let project = canonicalize_normalized_path(project);
    if !folders.iter().any(|folder| project.starts_with(folder)) {
        return Err("Reopen this chat’s project before starting a tool-capable run.".into());
    }
    Ok((root, visible))
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_chat_api::AdmissionScope;

    #[tokio::test]
    async fn tool_capability_requires_a_bound_project_and_a_ready_worker() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx).await;
        let mut thread = ThreadParams {
            id: "readiness".into(),
            admission_scope: Some(AdmissionScope::Global),
            ..Default::default()
        };
        assert!(require_provider_runtime(&app, &thread, true)
            .await
            .unwrap_err()
            .contains("Open a project"));
        require_provider_runtime(&app, &thread, false)
            .await
            .unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join(".refact")).unwrap();
        std::fs::write(
            root.join(".refact/coordination.yaml"),
            "python_tool_enabled: false\n",
        )
        .unwrap();
        thread.admission_scope = Some(AdmissionScope::Project {
            root: root.clone(),
        });
        thread.code_mode_enabled = Some(false);
        assert!(require_provider_runtime(&app, &thread, true)
            .await
            .unwrap_err()
            .contains("Open a project"));
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let folders = &app.gcx.documents_state.workspace_folders;
        *folders.lock().unwrap() = vec![other.clone()];
        assert!(require_provider_runtime(&app, &thread, true)
            .await
            .unwrap_err()
            .contains("Reopen"));
        folders.lock().unwrap().push(root.clone());
        let (actual_root, _) = python_execution_project(&app, &thread, None).await.unwrap();
        assert_eq!(actual_root, root);
        crate::python_tool::workspace::arm_save_fault(&root, "ready_timeout");
        require_provider_runtime(&app, &thread, false)
            .await
            .unwrap();
        let error = require_provider_runtime(&app, &thread, true)
            .await
            .unwrap_err();
        assert!(error.contains("worker gave no answer"), "{error}");
        require_provider_runtime(&app, &thread, true).await.unwrap();
    }
}
