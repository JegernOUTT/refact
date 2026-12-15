//! Test fixtures for the Python tool: a chat app with an in-thread kernel registry and an open
//! project, shared by core's tests and the Python tool runtime's tests.
use std::{sync::Arc, time::Duration};

use serde_json::json;
use tokio::sync::Mutex as AMutex;

use crate::{
    app_state::AppState, at_commands::at_commands::AtCommandsContext, call_validation::ChatMessage,
    python_tool::workspace::PythonWorkspace,
};

/// Warm the exact project's allow through the public workspace reader, then make the
/// file malformed. No clocks, concurrent writes or global-default assumptions.
pub async fn warm_malformed_workspace(dir: &std::path::Path, app: &AppState) -> PythonWorkspace {
    let path = crate::runtime_settings::project_coordination_path(&dir.join("project"));
    std::fs::write(&path, "python_tool_enabled: true\n").unwrap();
    let workspace = PythonWorkspace::for_chat(app, "python-test").await.unwrap();
    std::fs::write(path, "python_tool_enabled: [\n").unwrap();
    workspace
}

pub async fn fixture() -> (tempfile::TempDir, AppState, Arc<AMutex<AtCommandsContext>>) {
    fixture_with_secrets_file(None).await
}
/// `secrets_file` points the engine at a custom secrets source (`--secrets-yaml`), so tests
/// never create or load a file named `secrets.yaml`.
pub async fn fixture_with_secrets_file(
    secrets_file: Option<&str>,
) -> (tempfile::TempDir, AppState, Arc<AMutex<AtCommandsContext>>) {
    let dir = crate::test_paths::tempdir();
    let cache = dir.path().join("cache");
    fixture_in(dir, cache, secrets_file).await
}

pub async fn fixture_in(
    dir: tempfile::TempDir,
    cache: std::path::PathBuf,
    secrets_file: Option<&str>,
) -> (tempfile::TempDir, AppState, Arc<AMutex<AtCommandsContext>>) {
    let root = dir.path().join("project");
    std::fs::create_dir_all(root.join(".refact")).unwrap();
    let mut gcx =
        crate::global_context::tests::make_test_gcx_with_dirs(cache, dir.path().join("config"))
            .await;
    if let Some(name) = secrets_file {
        let path = dir.path().join(name);
        Arc::get_mut(&mut gcx)
            .expect("fresh test gcx")
            .cmdline
            .secrets_yaml = path.to_string_lossy().into_owned();
    }
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
    crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &root).await;
    let mut app = AppState::from_gcx(gcx).await;
    app.python_tool = Arc::new(crate::python_tool::PythonToolRuntime {
        registry: crate::python_tool::registry::KernelRegistry::new(
            crate::python_tool::registry::WorkerBackend::InThread,
        ),
        ..Default::default()
    });
    let mut session = crate::chat::types::ChatSession::new("python-test".into());
    // The chat belongs to the open project, as a chat created in it does.
    session.work_project_root = Some(root);
    app.chat
        .sessions
        .write()
        .await
        .insert("python-test".into(), Arc::new(AMutex::new(session)));
    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            app.clone(),
            16384,
            20,
            false,
            vec![],
            "python-test".into(),
            None,
            "model".into(),
            None,
            None,
        )
        .await,
    ));
    (dir, app, ccx)
}
pub fn call(id: &str, code: &str, background: bool) -> crate::call_validation::ChatToolCall {
    serde_json::from_value(json!({"id":id,"type":"function","function":{"name":"python","arguments":json!({"code":code,"run_in_background":background}).to_string()}})).unwrap()
}
pub async fn execute(
    app: AppState,
    calls: &[crate::call_validation::ChatToolCall],
) -> Vec<ChatMessage> {
    let thread = app
        .chat
        .sessions
        .read()
        .await
        .get("python-test")
        .unwrap()
        .lock()
        .await
        .thread
        .clone();
    let messages = tokio::time::timeout(
        Duration::from_secs(20),
        crate::chat::tools::execute_tools(
            app.clone(),
            calls,
            &[],
            &thread,
            "agent",
            Some("model"),
            crate::chat::tools::ExecuteToolsOptions {
                structured_output: true,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("python fixture execution exceeded 20 seconds")
    .0;
    for message in &messages {
        if let Some(run_dir) = message
            .extra
            .get("python")
            .and_then(|python| python["run_dir"].as_str())
        {
            let path = std::path::Path::new(run_dir).join("result.json");
            tokio::time::timeout(Duration::from_secs(10), async {
                while !path.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }
    messages
}
