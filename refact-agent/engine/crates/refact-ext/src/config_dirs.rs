use std::path::{Path, PathBuf};

pub use refact_ext_common::config_dirs::{is_claude_dir, source_for_dir, CommandSource, ExtDirs};

pub async fn collect_md_files_recursive(dir: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    collect_md_non_recursive(dir, &mut result).await;
    result.sort();
    result
}

async fn collect_md_non_recursive(dir: &Path, result: &mut Vec<PathBuf>) {
    let mut dirs_to_visit = vec![dir.to_path_buf()];
    while let Some(current) = dirs_to_visit.pop() {
        let mut entries = match tokio::fs::read_dir(&current).await {
            Ok(e) => e,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_dir() {
                dirs_to_visit.push(path);
            } else if path.extension().map(|e| e == "md").unwrap_or(false) {
                result.push(path);
            }
        }
    }
}
