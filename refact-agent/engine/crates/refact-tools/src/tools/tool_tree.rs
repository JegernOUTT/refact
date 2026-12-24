#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct TreeOutput {
    pub root: Option<String>,
    pub entries: Vec<TreeEntry>,
    pub truncated: bool,
}
#[derive(serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TreeEntryKind {
    File,
    Dir,
}
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct TreeEntry {
    pub path: String,
    pub kind: TreeEntryKind,
    pub size_bytes: Option<u64>,
    pub lines: Option<usize>,
}
fn tree_output(tree: &TreeNode, root: Option<String>, truncated: bool) -> TreeOutput {
    fn collect(node: &TreeNode, path: std::path::PathBuf, entries: &mut Vec<TreeEntry>) {
        let mut children = node.children.iter().collect::<Vec<_>>();
        children.sort_by(|a, b| a.0.cmp(b.0));
        for (name, child) in children {
            let path = path.join(name);
            entries.push(TreeEntry {
                path: child
                    .source_path
                    .as_ref()
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned(),
                kind: if child.is_dir() {
                    TreeEntryKind::Dir
                } else {
                    TreeEntryKind::File
                },
                size_bytes: child.file_size,
                lines: child.line_count,
            });
            collect(child, path, entries);
        }
    }
    let mut entries = Vec::new();
    collect(tree, std::path::PathBuf::new(), &mut entries);
    TreeOutput {
        root,
        entries,
        truncated,
    }
}

use std::sync::Arc;
use std::collections::HashMap;
use serde_json::Value;
use tracing::warn;
use async_trait::async_trait;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::at_commands::at_file::return_one_candidate_or_a_good_error;
use crate::at_commands::at_tree::{tree_for_tools_ex, BuildBudget, TreeNode, MAX_TREE_PATHS};
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, json_schema_from_params,
};
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum};
use crate::postprocessing::pp_command_output::OutputFilter;
use crate::files_correction::{
    correct_to_nearest_dir_path, correct_to_nearest_filename, get_unscoped_project_dirs,
    paths_from_anywhere,
};
use crate::files_in_workspace::{filter_privacy_allowed_files, ls_files_limited};
use crate::knowledge_index::format_related_memories_section;
use crate::tools::scope_utils::{
    format_scope_notices, is_worktree_root_alias, list_execution_scope_root_limited,
    list_scoped_files_under_dir_limited, resolve_existing_path_with_execution_scope,
};
use crate::tools::native_enrichment::{workspace_roots, NativeReferences};

pub struct ToolTree {
    pub config_path: String,
}

fn preformat_path(path: &String) -> String {
    if path == "/" || path == "\\" {
        return path.clone();
    }
    path.trim_end_matches(&['/', '\\'][..]).to_string()
}

#[async_trait]
impl Tool for ToolTree {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "tree".to_string(),
            display_name: "Tree".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: true,
            description: "Get a files tree for the project. Shows file sizes and line counts. Optionally limit files per folder with max_files. Hidden folders, __pycache__, node_modules, and binary files are excluded.".to_string(),
            input_schema: json_schema_from_params(&[("path", "string", "An absolute path to get files tree for. Do not pass it if you need a full project tree."), ("use_ast", "boolean", "If true, for each file an array of AST symbols will appear as well as its filename"), ("max_files", "integer", "Maximum files to show per folder before truncating (default: all). Root folder is never truncated.")], &[]),
            output_schema: Some(refact_tool_api::tool_output::output_schema_for::<TreeOutput>()),
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (gcx, execution_scope, abort_flag, memory_reader) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.app.gcx.clone(),
                cgcx.execution_scope.clone(),
                cgcx.abort_flag.clone(),
                crate::tools::tool_task_memory::related_memory_access_context(
                    cgcx.task_meta.as_ref(),
                ),
            )
        };
        if let Some(scope) = execution_scope.as_ref() {
            scope.ensure_active_root()?;
        }
        let mut build_budget = BuildBudget::new(MAX_TREE_PATHS, Some(abort_flag.clone()));
        let scoped_enforced = execution_scope
            .as_ref()
            .map(|scope| scope.is_enforced())
            .unwrap_or(false);
        let paths_from_anywhere = if scoped_enforced {
            vec![]
        } else {
            paths_from_anywhere(gcx.clone()).await
        };

        let path_mb = match args.get("path") {
            Some(Value::String(s)) => Some(preformat_path(s)),
            Some(v) => return Err(format!("argument `path` is not a string: {:?}", v)),
            None => None,
        };
        let path_mb_for_related = path_mb.clone();
        let use_ast = match args.get("use_ast") {
            Some(Value::Null) | None => false,
            Some(value) => refact_tool_api::coerce_bool(value)
                .ok_or_else(|| format!("argument `use_ast` is not a boolean: {:?}", value))?,
        };
        let max_files = match args.get("max_files") {
            Some(Value::Number(n)) => n
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| "argument `max_files` must be a non-negative integer".to_string())?,
            Some(v) => return Err(format!("argument `max_files` is not an integer: {:?}", v)),
            None => usize::MAX,
        };

        let mut scope_notices = vec![];
        let (tree, is_root_query) = if scoped_enforced {
            let scope = execution_scope.as_ref().unwrap();
            match path_mb.clone() {
                Some(path) => {
                    if is_worktree_root_alias(&path) {
                        let listing = list_execution_scope_root_limited(
                            gcx.clone(),
                            scope,
                            true,
                            MAX_TREE_PATHS,
                            Some(&abort_flag),
                        )
                        .await?;
                        build_budget.truncated |= listing.truncated;
                        (
                            TreeNode::build_relative_with_budget(
                                &listing.files,
                                scope.effective_root(),
                                &mut build_budget,
                            ),
                            true,
                        )
                    } else {
                        let resolved = resolve_existing_path_with_execution_scope(
                            gcx.clone(),
                            Some(scope),
                            &path,
                        )
                        .await?
                        .ok_or_else(|| format!("Failed to resolve scoped path '{}'", path))?;
                        scope_notices.extend(resolved.notices);
                        if resolved.path.is_file() {
                            return Err(format!("⚠️ '{}' is a file, not a directory. 💡 Use cat('{}') to read it, or tree() without path for project root", path, path));
                        }
                        if !resolved.path.is_dir() {
                            return Err(format!(
                                "Path '{}' is not a directory",
                                resolved.path.display()
                            ));
                        }
                        let listing = list_scoped_files_under_dir_limited(
                            gcx.clone(),
                            &resolved.path,
                            true,
                            true,
                            MAX_TREE_PATHS,
                            Some(&abort_flag),
                        )
                        .await?;
                        build_budget.truncated |= listing.truncated;
                        (
                            TreeNode::build_relative_with_budget(
                                &listing.files,
                                &resolved.path,
                                &mut build_budget,
                            ),
                            false,
                        )
                    }
                }
                None => {
                    let listing = list_execution_scope_root_limited(
                        gcx.clone(),
                        scope,
                        true,
                        MAX_TREE_PATHS,
                        Some(&abort_flag),
                    )
                    .await?;
                    build_budget.truncated |= listing.truncated;
                    (
                        TreeNode::build_relative_with_budget(
                            &listing.files,
                            scope.effective_root(),
                            &mut build_budget,
                        ),
                        true,
                    )
                }
            }
        } else {
            match path_mb.clone() {
                Some(path) => {
                    let file_candidates =
                        correct_to_nearest_filename(gcx.clone(), &path, false, 10).await;
                    let dir_candidates =
                        correct_to_nearest_dir_path(gcx.clone(), &path, false, 10).await;
                    if dir_candidates.is_empty() && !file_candidates.is_empty() {
                        return Err(format!("⚠️ '{}' is a file, not a directory. 💡 Use cat('{}') to read it, or tree() without path for project root", path, path));
                    }

                    let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
                    let candidate = return_one_candidate_or_a_good_error(
                        gcx.clone(),
                        &path,
                        &dir_candidates,
                        &project_dirs,
                        true,
                    )
                    .await?;
                    let true_path = crate::files_correction::canonical_path(candidate);

                    let all_project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
                    let is_within_project_dirs =
                        all_project_dirs.iter().any(|p| true_path.starts_with(&p))
                            || project_dirs.iter().any(|p| true_path.starts_with(&p));
                    if !is_within_project_dirs && !gcx.cmdline.inside_container {
                        return Err(format!("⚠️ '{}' is outside project directories. 💡 Use tree() without path to see project root", path));
                    }

                    let indexing_everywhere =
                        crate::files_blocklist::reload_indexing_everywhere_if_needed(gcx.clone())
                            .await;
                    let listing = ls_files_limited(
                        &indexing_everywhere,
                        &true_path,
                        true,
                        MAX_TREE_PATHS,
                        Some(&abort_flag),
                    )
                    .unwrap_or_default();
                    build_budget.truncated |= listing.truncated;
                    let paths_in_dir =
                        filter_privacy_allowed_files(gcx.clone(), listing.files).await;

                    (
                        TreeNode::build_with_budget(&paths_in_dir, &[true_path], &mut build_budget),
                        false,
                    )
                }
                None => {
                    let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
                    (
                        TreeNode::build_with_budget(
                            &paths_from_anywhere,
                            &project_dirs,
                            &mut build_budget,
                        ),
                        true,
                    )
                }
            }
        };

        let content = tree_for_tools_ex(
            ccx.clone(),
            &tree,
            use_ast,
            max_files,
            is_root_query,
            build_budget.truncated,
        )
        .await
        .map_err(|err| {
            warn!("tree_for_tools err: {}", err);
            err
        })?;
        let content = if content.is_empty() {
            "No files found in the specified path.".to_string()
        } else {
            content
        };
        let content = format!("{}{}", format_scope_notices(&scope_notices), content);

        let roots = workspace_roots(&gcx, execution_scope.as_ref());
        let source_paths = tree.source_paths_limited(33);
        let mut references = NativeReferences::new();
        for path in source_paths.iter().take(32) {
            references.add_path(path, &roots, 0, 0, "listed", None, "tree");
        }
        if source_paths.len() > 32 || build_budget.truncated {
            references.mark_truncated();
        }

        // Append related memories (short form). Since tree() is directory-oriented,
        // we try to surface memories that reference the directory itself via related_files.
        let related_section = {
            let idx_arc = { gcx.knowledge_index.clone() };
            let idx_guard = idx_arc.lock().await;
            let path_key = path_mb_for_related.clone();
            let mut keys: Vec<String> = Vec::new();
            if let Some(path) = path_key {
                keys.push(path);
            }
            keys.sort();
            keys.dedup();
            let cards = idx_guard.related_for_related_files(&keys, 8);
            format_related_memories_section(&cards, &memory_reader)
        };

        Ok((
            false,
            vec![ContextEnum::ChatMessage({
                let mut message = ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(format!("{}{}", content, related_section)),
                    tool_calls: None,
                    tool_call_id: tool_call_id.clone(),
                    output_filter: Some(OutputFilter::no_limits()),
                    ..Default::default()
                };
                message.extra.insert(
                    refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
                    serde_json::to_value(tree_output(
                        &tree,
                        path_mb.clone(),
                        build_budget.truncated
                            || !scope_notices.is_empty()
                            || content
                                .lines()
                                .any(|line| line.trim_start().starts_with("...+")),
                    ))
                    .unwrap(),
                );
                references.attach(&mut message);
                message
            })],
        ))
    }
}

#[cfg(test)]
mod privacy_and_bounds_tests {
    use super::*;
    use crate::at_commands::at_commands::AtCommandsContext;
    use crate::call_validation::{ChatContent, ContextEnum};
    use crate::worktrees::types::WorktreeMeta;
    use std::fs;
    use std::path::PathBuf;

    struct Fixture {
        _temp: tempfile::TempDir,
        worktree: WorktreeMeta,
        root: PathBuf,
        source: PathBuf,
    }

    fn make_fixture() -> Fixture {
        let temp = tempfile::Builder::new()
            .prefix("refact-tree-privacy-")
            .tempdir()
            .unwrap();
        let root = temp
            .path()
            .join(".cache")
            .join("refact")
            .join("worktrees")
            .join("wt")
            .join("proj");
        let source = temp.path().join("source");
        fs::create_dir_all(root.join("subdir")).unwrap();
        fs::create_dir_all(source.join("subdir")).unwrap();
        fs::write(root.join("subdir").join("allowed.rs"), "fn allowed() {}\n").unwrap();
        fs::write(
            root.join("subdir").join("secret.blocked"),
            "SECRET_TOKEN=abcdef\n",
        )
        .unwrap();
        let root = dunce::simplified(&fs::canonicalize(root).unwrap()).to_path_buf();
        let source = dunce::simplified(&fs::canonicalize(source).unwrap()).to_path_buf();
        let worktree = WorktreeMeta {
            id: "wt-tree-privacy".to_string(),
            kind: "chat".to_string(),
            root: root.clone(),
            source_workspace_root: source.clone(),
            repo_root: source.clone(),
            branch: Some("feature".to_string()),
            base_branch: Some("main".to_string()),
            base_commit: Some("base".to_string()),
            task_id: None,
            card_id: None,
            agent_id: None,
            enforce: true,
        };
        Fixture {
            _temp: temp,
            worktree,
            root,
            source,
        }
    }

    async fn make_gcx(
        fixture: &Fixture,
        blocked: Vec<String>,
    ) -> Arc<crate::global_context::GlobalContext> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![fixture.source.clone()];
        {
            crate::privacy::save_privacy_policy(
                gcx.clone(),
                refact_privacy::PrivacyPolicy {
                    blocked,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        gcx
    }

    async fn make_ccx(
        gcx: Arc<crate::global_context::GlobalContext>,
        worktree: WorktreeMeta,
    ) -> Arc<AMutex<AtCommandsContext>> {
        Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                crate::app_state::AppState::from_gcx(gcx).await,
                4096,
                20,
                false,
                vec![],
                "chat".to_string(),
                None,
                "model".to_string(),
                None,
                Some(worktree),
            )
            .await,
        ))
    }

    fn tool_text(results: &[ContextEnum]) -> String {
        results
            .iter()
            .filter_map(|item| match item {
                ContextEnum::ChatMessage(message) => match &message.content {
                    ChatContent::SimpleText(text) => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn tool_enrichment(results: &[ContextEnum]) -> refact_chat_api::ToolEnrichment {
        results
            .iter()
            .find_map(|item| match item {
                ContextEnum::ChatMessage(message) if message.role == "tool" => {
                    refact_chat_api::tool_enrichment_from_extra(&message.extra)
                }
                _ => None,
            })
            .expect("tool enrichment")
    }

    #[tokio::test]
    async fn tree_shows_all_nested_files_unless_a_folder_limit_is_requested() {
        let fixture = make_fixture();
        let nested = fixture.root.join("subdir/nested");
        fs::create_dir(&nested).unwrap();
        for n in 0..15 {
            fs::write(nested.join(format!("item{n:02}.rs")), "fn item() {}\n").unwrap();
        }
        let gcx = make_gcx(&fixture, vec!["*.blocked".into()]).await;
        let ccx = make_ccx(gcx, fixture.worktree.clone()).await;
        let mut tool = ToolTree {
            config_path: String::new(),
        };
        let mut args = HashMap::from([(
            "path".into(),
            Value::from(fixture.root.join("subdir").to_string_lossy().to_string()),
        )]);
        for count in [15, 2] {
            let (_, results) = tool
                .tool_execute(ccx.clone(), &"tree-call".into(), &args)
                .await
                .unwrap();
            let text = tool_text(&results);
            assert_eq!(text.matches("item").count(), count, "{text}");
            assert_eq!(text.contains("item14.rs"), count == 15);
            assert!(!text.contains("secret.blocked"));
            args.insert("max_files".into(), Value::from(2));
        }
    }

    #[tokio::test]
    async fn a_project_below_a_hidden_folder_is_listed_without_a_worktree() {
        let fixture = make_fixture();
        let gcx = make_gcx(&fixture, vec!["*.blocked".into()]).await;
        let subdir = fixture.root.join("subdir");
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![fixture.root.clone()];
        *gcx.documents_state.workspace_files.lock().unwrap() = vec![subdir.join("allowed.rs")];
        let mut worktree = fixture.worktree.clone();
        worktree.enforce = false;
        let ccx = make_ccx(gcx, worktree).await;
        let mut tool = ToolTree {
            config_path: String::new(),
        };
        let subdir = Value::from(subdir.to_string_lossy().to_string());
        for args in [HashMap::new(), HashMap::from([("path".into(), subdir)])] {
            let (_, results) = tool
                .tool_execute(ccx.clone(), &"tree-call".into(), &args)
                .await
                .unwrap();
            let text = tool_text(&results);
            assert!(text.contains("allowed.rs"), "{args:?}: {text}");
            assert!(!text.contains("secret.blocked"), "{args:?}: {text}");
        }
    }

    #[tokio::test]
    async fn scoped_subdir_tree_hides_privacy_blocked_files() {
        let fixture = make_fixture();
        let gcx = make_gcx(&fixture, vec!["*.blocked".to_string()]).await;
        let ccx = make_ccx(gcx, fixture.worktree.clone()).await;
        let mut tool = ToolTree {
            config_path: String::new(),
        };
        let tool_call_id = "tree-call".to_string();
        let subdir = fixture.root.join("subdir").to_string_lossy().to_string();
        let args = HashMap::from_iter([("path".to_string(), Value::String(subdir))]);

        let (_corrections, results) = tool.tool_execute(ccx, &tool_call_id, &args).await.unwrap();
        let text = tool_text(&results);

        assert!(
            text.contains("allowed.rs"),
            "allowed file must be listed: {text}"
        );
        assert!(
            !text.contains("secret.blocked"),
            "privacy-blocked file must not leak into the tree listing: {text}"
        );
        assert!(!text.contains("SECRET_TOKEN"), "{text}");
        let enrichment = tool_enrichment(&results);
        assert_eq!(enrichment.references.len(), 1);
        assert_eq!(enrichment.references[0].target, "subdir/allowed.rs");
        assert_eq!(enrichment.references[0].status.as_deref(), Some("listed"));
        assert_eq!(enrichment.references[0].source.as_deref(), Some("tree"));
    }
}
