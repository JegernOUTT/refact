use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::fs;

use async_trait::async_trait;
use tokio::sync::Mutex as AMutex;
use tracing::warn;

use crate::at_commands::at_commands::{AtCommand, AtCommandsContext, AtParam};
use crate::at_commands::at_file::return_one_candidate_or_a_good_error;
use crate::at_commands::execute_at::AtCommandMember;
use crate::call_validation::{ChatMessage, ContextEnum};
use crate::files_correction::{
    correct_to_nearest_dir_path, get_unscoped_project_dirs, paths_from_anywhere,
};
use crate::tools::scope_utils::{
    format_scope_notices, is_worktree_root_alias, list_execution_scope_root_limited,
    list_scoped_files_under_dir_limited, resolve_existing_path_with_execution_scope,
};

const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "webp", "svg", "mp3", "mp4", "wav", "avi", "mov",
    "mkv", "flv", "webm", "zip", "tar", "gz", "rar", "7z", "bz2", "xz", "exe", "dll", "so",
    "dylib", "bin", "obj", "o", "a", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "woff",
    "woff2", "ttf", "otf", "eot", "pyc", "pyo", "class", "jar", "war", "db", "sqlite", "sqlite3",
    "lock", "sum",
];

const SKIP_DIRS: &[&str] = &[
    "__pycache__",
    "node_modules",
    ".git",
    ".svn",
    ".hg",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
];

pub const MAX_FILES_HARD_CAP: usize = 1000;

pub const MAX_TREE_PATHS: usize = 20_000;

/// Larger files are listed without the number of their lines.
const MAX_COUNTED_BYTES: u64 = 8 * 1024 * 1024;

const LEFT_OUT: &str = "Hidden, ignored, generated and binary files are not listed.";

pub fn sanitize_max_files(requested: usize) -> usize {
    requested.clamp(1, MAX_FILES_HARD_CAP)
}

pub struct BuildBudget {
    remaining_paths: usize,
    pub truncated: bool,
    abort_flag: Option<Arc<AtomicBool>>,
}

impl BuildBudget {
    pub fn new(max_paths: usize, abort_flag: Option<Arc<AtomicBool>>) -> Self {
        BuildBudget {
            remaining_paths: max_paths,
            truncated: false,
            abort_flag,
        }
    }

    fn aborted(&self) -> bool {
        self.abort_flag
            .as_ref()
            .map(|flag| flag.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    fn take_one(&mut self) -> bool {
        if self.aborted() {
            self.truncated = true;
            return false;
        }
        if self.remaining_paths == 0 {
            self.truncated = true;
            return false;
        }
        self.remaining_paths -= 1;
        true
    }
}

pub struct AtTree {
    pub params: Vec<Box<dyn AtParam>>,
}

impl AtTree {
    pub fn new() -> Self {
        AtTree {
            params: vec![],
        }
    }
}

pub struct TreeNode {
    pub children: HashMap<String, TreeNode>,
    pub file_size: Option<u64>,
    pub line_count: Option<usize>,
    pub source_path: Option<PathBuf>,
}

impl TreeNode {
    pub fn new() -> Self {
        TreeNode {
            children: HashMap::new(),
            file_size: None,
            line_count: None,
            source_path: None,
        }
    }

    pub fn build(paths: &[PathBuf]) -> Self {
        let mut budget = BuildBudget::new(MAX_TREE_PATHS, None);
        TreeNode::build_with_budget(paths, &[], &mut budget)
    }

    /// What is left out depends on the names below `roots`, not on where these are.
    pub fn build_with_budget(
        paths: &[PathBuf],
        roots: &[PathBuf],
        budget: &mut BuildBudget,
    ) -> Self {
        let mut root = TreeNode::new();
        for path in paths {
            let below = roots.iter().filter_map(|root| path.strip_prefix(root).ok());
            let below = below.min_by_key(|below| below.as_os_str().len());
            if should_skip_path(below.unwrap_or(path)) {
                continue;
            }
            if !budget.take_one() {
                break;
            }
            root.insert_path(path, path);
        }
        root
    }

    pub fn build_relative_with_budget(
        paths: &[PathBuf],
        base: &Path,
        budget: &mut BuildBudget,
    ) -> Self {
        let mut root = TreeNode::new();
        for path in paths {
            let display_path = path
                .strip_prefix(base)
                .unwrap_or(path.as_path())
                .to_path_buf();
            if should_skip_path(&display_path) {
                continue;
            }
            if !budget.take_one() {
                break;
            }
            root.insert_path(&display_path, path);
        }
        root
    }

    fn insert_path(&mut self, display_path: &Path, source_path: &Path) {
        let components: Vec<_> = display_path.components().collect();
        let last_idx = components.len().saturating_sub(1);
        let mut node = self;

        for (i, component) in components.iter().enumerate() {
            let key = component.as_os_str().to_string_lossy().to_string();
            node = node.children.entry(key).or_insert_with(TreeNode::new);

            if i == last_idx {
                node.source_path = Some(source_path.to_path_buf());
                if let Ok(meta) = fs::metadata(source_path) {
                    node.file_size = Some(meta.len());
                    if !is_binary_file(source_path) && meta.len() <= MAX_COUNTED_BYTES {
                        node.line_count = count_lines(source_path);
                    }
                }
            }
        }
    }

    pub fn is_dir(&self) -> bool {
        !self.children.is_empty()
    }

    pub fn source_paths_limited(&self, limit: usize) -> Vec<PathBuf> {
        fn collect(node: &TreeNode, paths: &mut Vec<PathBuf>, limit: usize) {
            if paths.len() >= limit {
                return;
            }
            if !node.is_dir() {
                if let Some(path) = &node.source_path {
                    paths.push(path.clone());
                }
                return;
            }
            let mut children = node.children.iter().collect::<Vec<_>>();
            children.sort_by(|left, right| left.0.cmp(right.0));
            for (_, child) in children {
                collect(child, paths, limit);
                if paths.len() >= limit {
                    break;
                }
            }
        }

        let mut paths = Vec::new();
        collect(self, &mut paths, limit);
        paths
    }
}

fn should_skip_path(path: &Path) -> bool {
    for component in path.components() {
        let name = component.as_os_str().to_string_lossy();
        if name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()) {
            return true;
        }
    }
    is_binary_file(path)
}

fn is_binary_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| BINARY_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

fn count_lines(path: &Path) -> Option<usize> {
    fs::read_to_string(path).ok().map(|c| c.lines().count())
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{}B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub enum TreeSymbols {
    Precomputed(HashMap<String, String>),
}

fn collect_source_paths(node: &TreeNode, out: &mut Vec<String>) {
    if !node.is_dir() {
        if let Some(sp) = &node.source_path {
            out.push(sp.to_string_lossy().to_string());
        }
    }
    for child in node.children.values() {
        collect_source_paths(child, out);
    }
}

fn print_symbols(src: &TreeSymbols, path: &Path) -> String {
    match src {
        TreeSymbols::Precomputed(map) => map
            .get(&path.to_string_lossy().to_string())
            .cloned()
            .unwrap_or_default(),
    }
}

fn print_files_tree(
    tree: &TreeNode,
    ast_db: Option<Arc<TreeSymbols>>,
    maxdepth: usize,
    max_files: usize,
    is_root_query: bool,
) -> String {
    fn traverse(
        node: &TreeNode,
        path: PathBuf,
        depth: usize,
        maxdepth: usize,
        max_files: usize,
        is_root_level: bool,
        ast_db: Option<Arc<TreeSymbols>>,
    ) -> Option<String> {
        if depth > maxdepth {
            return None;
        }

        let indent = "  ".repeat(depth);
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        if !node.is_dir() {
            let mut info = String::new();
            if let Some(size) = node.file_size {
                info.push_str(&format!(" [{}]", format_size(size)));
            }
            if let Some(lines) = node.line_count {
                info.push_str(&format!(" {}L", lines));
            }
            if let Some(src) = ast_db.clone() {
                let symbol_path = node.source_path.as_deref().unwrap_or(&path);
                info.push_str(&print_symbols(&src, symbol_path));
            }
            return Some(format!("{}{}{}\n", indent, name, info));
        }

        let mut output = format!("{}{}/\n", indent, name);
        let mut sorted_children: Vec<_> = node.children.iter().collect();
        sorted_children.sort_by(|a, b| {
            let a_is_dir = a.1.is_dir();
            let b_is_dir = b.1.is_dir();
            b_is_dir.cmp(&a_is_dir).then(a.0.cmp(b.0))
        });

        let total_files = sorted_children.iter().filter(|(_, c)| !c.is_dir()).count();

        let should_truncate = !is_root_level && total_files > max_files;
        let mut files_shown = 0;
        let mut hidden_files = 0;
        let mut hidden_dirs = 0;

        for (child_name, child) in &sorted_children {
            let mut child_path = path.clone();
            child_path.push(child_name);

            if !child.is_dir() && should_truncate && files_shown >= max_files {
                hidden_files += 1;
                continue;
            }

            if let Some(child_str) = traverse(
                child,
                child_path,
                depth + 1,
                maxdepth,
                max_files,
                false,
                ast_db.clone(),
            ) {
                output.push_str(&child_str);
                if !child.is_dir() {
                    files_shown += 1;
                }
            } else {
                if child.is_dir() {
                    hidden_dirs += 1;
                } else {
                    hidden_files += 1;
                }
            }
        }

        if hidden_dirs > 0 || hidden_files > 0 {
            output.push_str(&format!(
                "{}  ...+{} dirs, +{} files\n",
                indent, hidden_dirs, hidden_files
            ));
        }
        Some(output)
    }

    let mut result = String::new();
    let mut sorted_roots: Vec<_> = tree.children.iter().collect();
    sorted_roots.sort_by(|a, b| {
        let a_is_dir = a.1.is_dir();
        let b_is_dir = b.1.is_dir();
        b_is_dir.cmp(&a_is_dir).then(a.0.cmp(b.0))
    });
    for (name, node) in sorted_roots {
        if let Some(output) = traverse(
            node,
            PathBuf::from(name),
            0,
            maxdepth,
            max_files,
            is_root_query,
            ast_db.clone(),
        ) {
            result.push_str(&output);
        }
    }
    result
}

fn print_files_tree_with_budget(
    tree: &TreeNode,
    char_limit: usize,
    ast_db: Option<Arc<TreeSymbols>>,
    max_files: usize,
    is_root_query: bool,
) -> String {
    let depth1_output = print_files_tree(tree, ast_db.clone(), 1, max_files, is_root_query);
    if depth1_output.len() > char_limit {
        let truncated: String = depth1_output
            .chars()
            .take(char_limit.saturating_sub(20))
            .collect();
        return format!("{}...[truncated]", truncated);
    }
    let mut good_enough = depth1_output;
    for maxdepth in 2..20 {
        let bigger = print_files_tree(tree, ast_db.clone(), maxdepth, max_files, is_root_query);
        if bigger.len() > char_limit {
            break;
        }
        good_enough = bigger;
    }
    good_enough
}

pub async fn tree_for_tools(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tree: &TreeNode,
    use_ast: bool,
    max_files: usize,
    is_root_query: bool,
) -> Result<String, String> {
    tree_for_tools_ex(ccx, tree, use_ast, max_files, is_root_query, false).await
}

pub async fn tree_for_tools_ex(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tree: &TreeNode,
    use_ast: bool,
    max_files: usize,
    is_root_query: bool,
    build_truncated: bool,
) -> Result<String, String> {
    render_tree(
        ccx,
        tree,
        use_ast,
        max_files.max(1),
        is_root_query,
        build_truncated,
        None,
    )
    .await
}

async fn render_tree(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tree: &TreeNode,
    use_ast: bool,
    max_files: usize,
    is_root_query: bool,
    build_truncated: bool,
    char_limit: Option<usize>,
) -> Result<String, String> {
    let (gcx, abort_flag) = {
        let cgcx = ccx.lock().await;
        (cgcx.app.gcx.clone(), cgcx.abort_flag.clone())
    };

    let ast_db: Option<Arc<TreeSymbols>> = if !use_ast {
        None
    } else {
        let codegraph_opt = gcx.codegraph.lock().await.clone();
        match codegraph_opt {
            Some(service) => {
                let mut source_paths = Vec::new();
                collect_source_paths(tree, &mut source_paths);
                source_paths.truncate(MAX_TREE_PATHS);
                let mut map = HashMap::new();
                for sp in source_paths {
                    if abort_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let defs = service.doc_defs(&sp).await.unwrap_or_default();
                    let formatted = refact_codegraph::symbols_fmt::format_symbols_from_defs(&defs);
                    if !formatted.is_empty() {
                        map.insert(sp, formatted);
                    }
                }
                Some(Arc::new(TreeSymbols::Precomputed(map)))
            }
            None => None,
        }
    };

    let mut output = match char_limit {
        Some(limit) => print_files_tree_with_budget(tree, limit, ast_db, max_files, is_root_query),
        None => print_files_tree(tree, ast_db, usize::MAX, max_files, is_root_query),
    };
    if build_truncated {
        output.push_str(&format!(
            "\n⚠️ tree(): listing truncated at {} entries; some files/directories are not shown. 💡 Narrow the path to see a complete subtree.\n",
            MAX_TREE_PATHS
        ));
    }
    Ok(output)
}

#[async_trait]
impl AtCommand for AtTree {
    fn params(&self) -> &Vec<Box<dyn AtParam>> {
        &self.params
    }

    async fn at_execute(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        cmd: &mut AtCommandMember,
        args: &mut Vec<AtCommandMember>,
    ) -> Result<(Vec<ContextEnum>, String), String> {
        if let Some(scope) = ccx.lock().await.execution_scope.clone() {
            scope.ensure_active_root()?;
        }
        let (gcx, execution_scope, abort_flag) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.global_context.clone(),
                cgcx.execution_scope.clone(),
                cgcx.abort_flag.clone(),
            )
        };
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
        let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
        let filtered_paths: Vec<PathBuf> = paths_from_anywhere
            .into_iter()
            .filter(|path| project_dirs.iter().any(|pd| path.starts_with(pd)))
            .collect();

        // The rest belongs to the message.
        let mut has_path = false;
        *args = args
            .iter()
            .take_while(|arg| arg.text == "--ast" || !std::mem::replace(&mut has_path, true))
            .take(2)
            .cloned()
            .collect();

        let mut scope_notices = vec![];
        let (tree, is_root_query) = if scoped_enforced {
            let scope = execution_scope.as_ref().unwrap();
            match args.iter().find(|x| x.text != "--ast") {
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
                Some(arg) => {
                    let path = arg.text.clone();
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
                        if !resolved.path.is_dir() {
                            let e =
                                format!("Path '{}' is not a directory", resolved.path.display());
                            cmd.ok = false;
                            cmd.reason = Some(e.clone());
                            args.clear();
                            return Err(e);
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
            }
        } else {
            match args.iter().find(|x| x.text != "--ast") {
                None => (
                    TreeNode::build_with_budget(&filtered_paths, &project_dirs, &mut build_budget),
                    true,
                ),
                Some(arg) => {
                    let path = arg.text.clone();
                    let candidates =
                        correct_to_nearest_dir_path(gcx.clone(), &path, false, 10).await;
                    let candidate = return_one_candidate_or_a_good_error(
                        gcx.clone(),
                        &path,
                        &candidates,
                        &project_dirs,
                        true,
                    )
                    .await
                    .map_err(|e| {
                        cmd.ok = false;
                        cmd.reason = Some(e.clone());
                        args.clear();
                        e
                    })?;
                    let start_dir = PathBuf::from(candidate);
                    let is_below = |file: &PathBuf| file.starts_with(&start_dir);
                    let indexed = gcx.documents_state.workspace_files.clone();
                    let is_indexed = indexed.lock().unwrap().iter().any(is_below);
                    let paths: Vec<PathBuf> = if is_indexed {
                        filtered_paths.into_iter().filter(is_below).collect()
                    } else {
                        // The index has no hidden folders, for one.
                        let listing = list_scoped_files_under_dir_limited(
                            gcx.clone(),
                            &start_dir,
                            true,
                            true,
                            MAX_TREE_PATHS,
                            Some(&abort_flag),
                        )
                        .await?;
                        build_budget.truncated |= listing.truncated;
                        listing.files
                    };
                    (
                        TreeNode::build_with_budget(&paths, &[start_dir], &mut build_budget),
                        false,
                    )
                }
            }
        };

        let use_ast = args.iter().any(|x| x.text == "--ast");
        let char_limit = (ccx.lock().await.tokens_for_rag as f32 * 3.5) as usize;
        let tree = render_tree(
            ccx.clone(),
            &tree,
            use_ast,
            sanitize_max_files(10),
            is_root_query,
            build_budget.truncated,
            Some(char_limit),
        )
        .await
        .map_err(|err| {
            warn!("{}", err);
            err
        })?;

        let tree = match tree.trim_end() {
            "" => "tree(): no files to list",
            tree => tree,
        };
        let notices = format_scope_notices(&scope_notices);
        let tree = format!("{notices}{tree}\n{LEFT_OUT}");
        Ok((
            vec![ContextEnum::ChatMessage(ChatMessage::new(
                "plain_text".to_string(),
                tree,
            ))],
            "".to_string(),
        ))
    }
}

#[cfg(test)]
mod bounded_work_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn count_leaves(node: &TreeNode) -> usize {
        if !node.is_dir() {
            return if node.source_path.is_some() { 1 } else { 0 };
        }
        node.children.values().map(count_leaves).sum()
    }

    #[test]
    fn sanitize_max_files_clamps_into_positive_bounded_range() {
        assert_eq!(
            sanitize_max_files(0),
            1,
            "zero must become a positive value"
        );
        assert_eq!(sanitize_max_files(10), 10);
        assert_eq!(sanitize_max_files(MAX_FILES_HARD_CAP), MAX_FILES_HARD_CAP);
        assert_eq!(
            sanitize_max_files(MAX_FILES_HARD_CAP + 1),
            MAX_FILES_HARD_CAP,
            "huge requests must be capped"
        );
        assert_eq!(sanitize_max_files(usize::MAX), MAX_FILES_HARD_CAP);
    }

    #[test]
    fn build_with_budget_bounds_enumeration_and_reports_truncation() {
        let base = PathBuf::from("/tmp/refact-bounded-work-fixture");
        let paths: Vec<PathBuf> = (0..500)
            .map(|i| base.join(format!("file_{i}.rs")))
            .collect();

        let mut budget = BuildBudget::new(7, None);
        let tree = TreeNode::build_relative_with_budget(&paths, &base, &mut budget);

        assert!(
            budget.truncated,
            "budget should be marked truncated when input exceeds the cap"
        );
        let leaves = count_leaves(&tree);
        assert!(
            leaves <= 7,
            "only budgeted paths should be enumerated, got {leaves}"
        );
        assert!(leaves > 0, "some paths should still be enumerated");
    }

    #[test]
    fn build_with_budget_not_truncated_when_within_budget() {
        let base = PathBuf::from("/tmp/refact-bounded-work-small");
        let paths: Vec<PathBuf> = (0..3).map(|i| base.join(format!("file_{i}.rs"))).collect();

        let mut budget = BuildBudget::new(MAX_TREE_PATHS, None);
        let tree = TreeNode::build_relative_with_budget(&paths, &base, &mut budget);

        assert!(!budget.truncated, "small input should not truncate");
        assert_eq!(count_leaves(&tree), 3);
    }

    #[test]
    fn build_with_budget_stops_immediately_when_aborted() {
        let base = PathBuf::from("/tmp/refact-bounded-work-abort");
        let paths: Vec<PathBuf> = (0..100)
            .map(|i| base.join(format!("file_{i}.rs")))
            .collect();

        let abort = Arc::new(AtomicBool::new(true));
        let mut budget = BuildBudget::new(MAX_TREE_PATHS, Some(abort));
        let tree = TreeNode::build_relative_with_budget(&paths, &base, &mut budget);

        assert!(budget.truncated, "aborted build should report truncation");
        assert_eq!(
            count_leaves(&tree),
            0,
            "no paths should be enumerated once aborted"
        );
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;
    use crate::at_commands::execute_at::execute_at_commands_in_query;
    use crate::global_context::GlobalContext;

    struct Project {
        _dir: tempfile::TempDir,
        root: PathBuf,
        gcx: Arc<GlobalContext>,
    }

    impl Project {
        /// `place` is where it lies in the test's folder.
        async fn at(place: &str) -> Self {
            let dir = crate::test_paths::tempdir();
            let root = dir.path().join(place);
            fs::create_dir_all(&root).unwrap();
            let gcx = crate::global_context::tests::make_test_gcx().await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            Self {
                _dir: dir,
                root,
                gcx,
            }
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn indexed_file(&self, name: &str, text: &str) {
            let path = self.file(name, text);
            let mut files = self.gcx.documents_state.workspace_files.lock().unwrap();
            files.push(path);
        }

        /// The listing of a folder, or of the project.
        async fn listing(&self, folder: Option<&str>) -> String {
            let ccx = AtCommandsContext::new(
                self.gcx.clone(),
                32_768,
                1,
                false,
                vec![],
                "at-tree".into(),
                None,
                String::new(),
                None,
                None,
            )
            .await;
            let mut query = match folder {
                Some(folder) => format!("@tree {}", self.root.join(folder).display()),
                None => "@tree".into(),
            };
            let ccx = Arc::new(AMutex::new(ccx));
            let (found, members) = execute_at_commands_in_query(ccx, &mut query).await;
            match found.as_slice() {
                [ContextEnum::ChatMessage(message)] => message.content.content_text_only(),
                _ => panic!("{found:?} {members:?}"),
            }
        }
    }

    #[tokio::test]
    async fn where_a_project_lies_does_not_empty_its_listings() {
        for place in [".config/app", "build/app", "app"] {
            let project = Project::at(place).await;
            project.indexed_file("src/main.rs", "fn main() {}\n");
            project.indexed_file("node_modules/dep.js", "dep\n");
            project.indexed_file(".hidden/a.rs", "a\n");
            for folder in [None, Some("src/"), Some("")] {
                let listing = project.listing(folder).await;
                assert!(listing.contains("main.rs"), "{place} {folder:?}: {listing}");
                assert!(!listing.contains("dep.js"), "{place} {folder:?}: {listing}");
                assert!(!listing.contains("a.rs"), "{place} {folder:?}: {listing}");
                assert!(listing.ends_with(LEFT_OUT), "{listing}");
            }
        }
    }

    #[tokio::test]
    async fn a_folder_that_is_not_indexed_is_listed_from_disk() {
        let project = Project::at("app").await;
        project.indexed_file("src/main.rs", "fn main() {}\n");
        let open = project.file(".github/workflows/ci.yml", "on: push\n");
        project.file(".github/CODEOWNERS", "* @me\n");
        project.file(".github/deploy.key", "secret\n");
        // An editor of the user has it open, so there is one file that the engine knows.
        let document = refact_core::ast_types::Document::new(&open);
        project
            .gcx
            .documents_state
            .memory_document_map
            .lock()
            .await
            .insert(open, Arc::new(tokio::sync::RwLock::new(document)));
        let policy = refact_privacy::PrivacyPolicy {
            blocked: vec!["*.key".into()],
            ..Default::default()
        };
        crate::privacy::save_privacy_policy(project.gcx.clone(), policy)
            .await
            .unwrap();
        let listing = project.listing(Some(".github/")).await;
        assert!(listing.contains("ci.yml"), "{listing}");
        assert!(listing.contains("CODEOWNERS"), "{listing}");
        assert!(!listing.contains("deploy.key"), "{listing}");
        assert!(!listing.contains("main.rs"), "{listing}");
    }

    #[tokio::test]
    async fn a_listing_without_files_does_not_call_the_folder_empty() {
        let project = Project::at("app").await;
        project.indexed_file("assets/logo.png", "png");
        fs::create_dir(project.root.join("none")).unwrap();
        for folder in ["assets", "none"] {
            let listing = project.listing(Some(folder)).await;
            assert_eq!(listing, format!("tree(): no files to list\n{LEFT_OUT}"));
        }
    }

    #[tokio::test]
    async fn a_very_large_file_is_listed_without_reading_it() {
        let project = Project::at("app").await;
        project.indexed_file("logs/small.log", "one\ntwo\n");
        project.indexed_file("logs/big.log", "");
        let big = project.root.join("logs/big.log");
        let big = fs::File::options().write(true).open(big).unwrap();
        big.set_len(64 * 1024 * 1024).unwrap();
        let listing = project.listing(Some("logs")).await;
        assert!(listing.contains("small.log [8B] 2L\n"), "{listing}");
        assert!(listing.contains("big.log [64.0M]\n"), "{listing}");
    }
}
