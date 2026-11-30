use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use refact_worktrees::service::RegistryRevision;

use super::system_context::WorkspaceInstructionDiscovery;
use crate::global_context::GlobalContext;

#[derive(Clone, PartialEq, Eq)]
struct DiscoveryRevision {
    workspace: Vec<PathBuf>,
    registry: RegistryRevision,
    files: u64,
}

impl DiscoveryRevision {
    fn read(gcx: &GlobalContext) -> Self {
        Self {
            workspace: gcx
                .documents_state
                .workspace_folders
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            registry: refact_worktrees::service::registry_revision(&gcx.cache_dir),
            files: gcx.preamble_cache.files.load(Ordering::Acquire),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Revision {
    discovery: DiscoveryRevision,
    events: [u64; 7],
}

impl Revision {
    pub(crate) fn read(gcx: &GlobalContext) -> Self {
        let catalog = &gcx.tool_catalog_generations;
        Self {
            discovery: DiscoveryRevision::read(gcx),
            events: [
                catalog.customization.load(Ordering::Acquire),
                catalog.integrations.load(Ordering::Acquire),
                catalog.mcp.load(Ordering::Acquire),
                catalog.privacy.load(Ordering::Acquire),
                catalog.capabilities.load(Ordering::Acquire),
                gcx.ext_cache_generation.load(Ordering::Acquire),
                gcx.task_events_seq
                    .as_ref()
                    .map_or(0, |seq| seq.load(Ordering::Acquire)),
            ],
        }
    }

    pub(crate) fn with_current<T>(
        &self,
        gcx: &GlobalContext,
        apply: impl FnOnce() -> T,
    ) -> Option<T> {
        let _worktree = self.discovery.registry.try_read_current()?;
        let _files = gcx.preamble_cache.entries.lock().ok()?;
        (self == &Self::read(gcx)).then(apply)
    }
}

#[derive(Default)]
pub(crate) struct PreambleCache {
    files: AtomicU64,
    entries: Mutex<Vec<(DiscoveryRevision, Arc<WorkspaceInstructionDiscovery>)>>,
}

impl PreambleCache {
    pub(crate) fn invalidate_files(&self) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        self.files.fetch_add(1, Ordering::Release);
        entries.clear();
    }

    pub(crate) async fn discovery(
        &self,
        gcx: &GlobalContext,
        revision: &Revision,
    ) -> Result<Arc<WorkspaceInstructionDiscovery>, String> {
        let revision = &revision.discovery;
        if let Some(value) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(key, _)| key == revision)
            .map(|(_, value)| value.clone())
        {
            return Ok(value);
        }
        let value = Arc::new(
            WorkspaceInstructionDiscovery::collect(
                gcx.cache_dir.clone(),
                revision.workspace.clone(),
            )
            .await?,
        );
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if *revision == DiscoveryRevision::read(gcx) && revision.registry.try_read_current().is_some() {
            entries.clear();
            entries.push((revision.clone(), value.clone()));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovery_hits_and_events_invalidate_before_apply() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = &crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp.path().to_path_buf()];
        let before = Revision::read(gcx);
        let first = gcx.preamble_cache.discovery(gcx, &before).await.unwrap();
        let hit = gcx.preamble_cache.discovery(gcx, &before).await.unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        assert_eq!(before.with_current(gcx, || true), Some(true));
        for advance in [
            crate::global_context::ToolCatalogGenerations::advance_customization,
            crate::global_context::ToolCatalogGenerations::advance_integrations,
            crate::global_context::ToolCatalogGenerations::advance_mcp,
            crate::global_context::ToolCatalogGenerations::advance_privacy,
            crate::global_context::ToolCatalogGenerations::advance_capabilities,
        ] {
            let before = Revision::read(gcx);
            advance(&gcx.tool_catalog_generations);
            assert_eq!(before.with_current(gcx, || ()), None);
            let current = Revision::read(gcx);
            let reused = gcx.preamble_cache.discovery(gcx, &current).await.unwrap();
            assert!(Arc::ptr_eq(&first, &reused));
        }
        let before_file_change = Revision::read(gcx);
        gcx.preamble_cache.invalidate_files();
        assert_eq!(
            before_file_change.with_current(gcx, || panic!("stale file discovery applied")),
            None::<()>
        );
        let changed = Revision::read(gcx);
        let rescanned = gcx.preamble_cache.discovery(gcx, &changed).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &rescanned));
    }
    #[tokio::test]
    async fn shared_discovery_never_shares_tool_or_authority_instructions() {
        use crate::app_state::AppState;
        use crate::call_validation::{ChatMessage, ChatMeta};
        use crate::scratchpads::scratchpad_utils::HasRagResults;
        use std::collections::HashSet;

        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().to_path_buf();
        std::fs::write(workspace.join("AGENTS.md"), "shared-discovery-v1").unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.clone()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let mut registry =
            crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
                .await
                .unwrap();
        for (id, prompt) in [
            ("cache_writer", "writer-authority-v1"),
            ("cache_reader", "reader-authority"),
        ] {
            let mut mode = registry.modes["agent"].clone();
            mode.id = id.to_owned();
            mode.prompt =
                format!("{prompt}\n%TRAJECTORY_LABEL_INSTRUCTIONS%\n%CODEGRAPH_INSTRUCTIONS%");
            registry.modes.insert(mode.id.clone(), mode);
        }
        gcx.project_registry_cache
            .write()
            .unwrap()
            .insert(workspace.clone(), registry.clone());

        async fn assemble(
            app: &AppState,
            discovery: &WorkspaceInstructionDiscovery,
            chat_id: &str,
            mode: &str,
            tool: &str,
        ) -> (String, String) {
            let meta = ChatMeta {
                chat_id: chat_id.to_owned(),
                chat_mode: mode.to_owned(),
                include_project_info: true,
                ..Default::default()
            };
            let (messages, _) = super::super::prompts::prepend_with_workspace_discovery(
                app.clone(),
                vec![ChatMessage::new("user".into(), "test".into())],
                &meta,
                &None,
                &mut HasRagResults::new(),
                HashSet::from([tool.to_owned()]),
                mode,
                "fixture",
                Some(discovery),
            )
            .await;
            let shared = messages
                .iter()
                .find(|msg| {
                    msg.tool_call_id == super::super::system_context::PROJECT_CONTEXT_MARKER
                })
                .unwrap();
            let crate::call_validation::ChatContent::ContextFiles(files) = &shared.content else {
                panic!("expected workspace instruction files")
            };
            (
                messages[0].content.content_text_only(),
                files
                    .iter()
                    .map(|file| file.file_content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }

        let revision = Revision::read(&gcx);
        let warm = gcx.preamble_cache.discovery(&gcx, &revision).await.unwrap();
        let hit = gcx.preamble_cache.discovery(&gcx, &revision).await.unwrap();
        assert!(Arc::ptr_eq(&warm, &hit));
        let (writer, shared) = assemble(
            &app,
            &hit,
            "writer-chat",
            "cache_writer",
            "set_trajectory_label",
        )
        .await;
        assert!(writer.contains("writer-authority-v1") && writer.contains("set_trajectory_label"));
        assert!(!writer.contains("reader-authority") && !writer.contains("codegraph_overview"));
        assert!(shared.contains("shared-discovery-v1"));
        let (reader, shared) =
            assemble(&app, &hit, "reader-chat", "cache_reader", "codegraph_overview").await;
        assert!(reader.contains("reader-authority") && reader.contains("codegraph_overview"));
        assert!(!reader.contains("writer-authority") && !reader.contains("set_trajectory_label"));
        assert!(shared.contains("shared-discovery-v1"));

        registry.modes.get_mut("cache_writer").unwrap().prompt = "writer-authority-v2".to_owned();
        gcx.project_registry_cache
            .write()
            .unwrap()
            .insert(workspace.clone(), registry);
        gcx.tool_catalog_generations.advance_customization();
        assert_eq!(revision.with_current(&gcx, || reader.clone()), None);
        std::fs::remove_file(workspace.join("AGENTS.md")).unwrap();
        std::fs::write(workspace.join("CLAUDE.md"), "shared-discovery-v2").unwrap();
        gcx.preamble_cache.invalidate_files();
        let current = Revision::read(&gcx);
        let fresh = gcx.preamble_cache.discovery(&gcx, &current).await.unwrap();
        assert!(!Arc::ptr_eq(&fresh, &hit));
        let (reader, shared) = assemble(
            &app,
            &fresh,
            "reader-chat",
            "cache_reader",
            "codegraph_overview",
        )
        .await;
        assert!(reader.contains("reader-authority") && reader.contains("codegraph_overview"));
        assert!(!reader.contains("writer-authority") && !reader.contains("set_trajectory_label"));
        assert!(shared.contains("shared-discovery-v2"));
        assert!(!shared.contains("shared-discovery-v1"));
        assert_eq!(current.with_current(&gcx, || ()), Some(()));
    }
}
