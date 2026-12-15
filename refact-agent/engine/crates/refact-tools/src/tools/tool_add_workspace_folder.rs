use std::sync::Arc;
use std::collections::HashMap;
use std::path::PathBuf;
use serde_json::Value;
use async_trait::async_trait;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, json_schema_from_params,
};
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum};
use crate::files_in_workspace::{enqueue_all_files_from_workspace_folders, notify_workspace_changed};

pub struct ToolAddWorkspaceFolder {
    pub config_path: String,
}

struct WorkspaceChangeNotice(Option<Arc<crate::global_context::GlobalContext>>);

impl Drop for WorkspaceChangeNotice {
    fn drop(&mut self) {
        if let Some(gcx) = self.0.take() {
            notify_workspace_changed(&gcx);
        }
    }
}

#[async_trait]
impl Tool for ToolAddWorkspaceFolder {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "add_workspace_folder".to_string(),
            display_name: "Add Workspace Folder".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Add a folder to the workspace so its files become available for search and editing. Use this when you need to access files in a directory that isn't currently indexed (e.g., submodules, extra_repos, or external directories).".to_string(),
            input_schema: json_schema_from_params(&[("path", "string", "Absolute path to the folder to add to the workspace.")], &["path"]),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let path_str = match args.get("path") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => return Err(format!("argument 'path' must be a string, got: {:?}", v)),
            None => return Err("Missing required argument 'path'".to_string()),
        };

        let path = PathBuf::from(&path_str);

        if !path.exists() {
            return Err(format!("Path does not exist: {}", path_str));
        }
        if !path.is_dir() {
            return Err(format!("Path is not a directory: {}", path_str));
        }

        let abs_path = dunce::canonicalize(&path)
            .map_err(|e| format!("Failed to resolve path '{}': {}", path_str, e))?;

        let gcx = ccx.lock().await.app.gcx.clone();
        crate::privacy::check_submitted_workspace_root(&gcx.cache_dir, &path, &abs_path)?;

        let already_exists = {
            let workspace_folders = gcx.documents_state.workspace_folders.lock().unwrap();
            workspace_folders.contains(&abs_path)
        };

        if already_exists {
            let msg = format!("Folder is already in workspace: {}", abs_path.display());
            return Ok((
                false,
                vec![ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(msg),
                    tool_calls: None,
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                })],
            ));
        }

        let changed = crate::privacy::change_workspace_roots(&gcx, |folders| {
            crate::workspace_roots::add_workspace_root_to_set(folders, abs_path.clone())
        })
        .await?;

        let notice = WorkspaceChangeNotice(changed.then(|| gcx.clone()));
        let file_count = enqueue_all_files_from_workspace_folders(gcx.clone(), false).await;
        drop(notice);
        let msg = format!(
            "Successfully added folder to workspace: {}\nWorkspace now contains {} files.",
            abs_path.display(),
            file_count
        );

        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(msg),
                tool_calls: None,
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn add_folder_fixture() -> (
        tempfile::TempDir,
        Arc<crate::global_context::GlobalContext>,
        Arc<AMutex<AtCommandsContext>>,
        HashMap<String, Value>,
        PathBuf,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let folder = temp.path().join("extra");
        std::fs::create_dir_all(&folder).unwrap();
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let ccx = Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app,
                4096,
                10,
                false,
                vec![],
                "add-folder-test".into(),
                None,
                String::new(),
                None,
                None,
            )
            .await,
        ));
        let args = HashMap::from([(
            "path".to_string(),
            Value::String(folder.to_string_lossy().into_owned()),
        )]);
        let root = dunce::canonicalize(&folder).unwrap();
        (temp, gcx, ccx, args, root)
    }

    fn has_root(gcx: &crate::global_context::GlobalContext, root: &std::path::Path) -> bool {
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .iter()
            .any(|folder| dunce::simplified(folder) == dunce::simplified(root))
    }

    #[tokio::test]
    async fn added_folder_publishes_the_workspace_change() {
        let (_temp, gcx, ccx, args, root) = add_folder_fixture().await;
        let before = gcx.client_state.workspace_generation();
        let mut changes = gcx.workspace_changed_tx.as_ref().unwrap().subscribe();
        let mut announced = gcx.workspace_changed_tx.as_ref().unwrap().subscribe();
        let observer = tokio::spawn({
            let gcx = gcx.clone();
            let root = root.clone();
            async move {
                announced.recv().await.unwrap();
                has_root(&gcx, &root)
            }
        });
        ToolAddWorkspaceFolder {
            config_path: String::new(),
        }
        .tool_execute(ccx.clone(), &"add-folder-call".to_string(), &args)
        .await
        .unwrap();
        assert!(has_root(&gcx, &root));
        assert_ne!(
            gcx.client_state.workspace_generation(),
            before,
            "the root change was not published"
        );
        let observed = tokio::time::timeout(std::time::Duration::from_secs(30), observer)
            .await
            .expect("the root change was never announced")
            .unwrap();
        assert!(
            observed,
            "the change was announced before the roots changed"
        );
        assert_eq!(changes.try_recv(), Ok(()));
        ToolAddWorkspaceFolder {
            config_path: String::new(),
        }
        .tool_execute(ccx, &"add-folder-again".to_string(), &args)
        .await
        .unwrap();
        assert_eq!(
            changes.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty),
            "an unchanged workspace was announced as changed"
        );
    }

    #[tokio::test]
    async fn a_cancelled_folder_scan_still_announces_the_change() {
        let (_temp, gcx, ccx, args, root) = add_folder_fixture().await;
        let mut changes = gcx.workspace_changed_tx.as_ref().unwrap().subscribe();
        let scan = gcx.documents_state.cache_dirty.clone();
        let blocked = scan.lock().await;
        let mut tool = ToolAddWorkspaceFolder {
            config_path: String::new(),
        };
        let call_id = "add-folder-cancelled".to_string();
        let mut call = tool.tool_execute(ccx, &call_id, &args);
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !has_root(&gcx, &root) {
                tokio::select! {
                    biased;
                    _ = &mut call => panic!("the folder scan finished while it was blocked"),
                    _ = tokio::task::yield_now() => {}
                }
            }
        })
        .await
        .expect("the folder was never added");
        assert_eq!(
            changes.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty),
            "the change was announced before the folder scan ended"
        );
        drop(call);
        drop(blocked);
        assert_eq!(
            changes.try_recv(),
            Ok(()),
            "a cancelled folder scan lost the workspace change"
        );
    }
}
