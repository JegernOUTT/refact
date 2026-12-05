//! Discover and load skills from explicitly supplied extension roots.

use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

use crate::identity::validate_skill_id;
use crate::metadata::{parse_skill_full, parse_skill_index, SkillFull, SkillIndex};
use crate::provenance::CommandSource;
use crate::source::{source_for_dir, ExtDirs};

const MAX_FILE_SIZE: u64 = 100 * 1024;
const SKILL_INDEX_READ_BYTES: usize = 4096;

async fn skill_md_exists_case_sensitive(skill_dir: &Path) -> bool {
    let mut read_dir = match tokio::fs::read_dir(skill_dir).await {
        Ok(rd) => rd,
        Err(_) => return false,
    };
    while let Ok(Some(entry)) = read_dir.next_entry().await {
        if entry.file_name() == "SKILL.md" {
            return true;
        }
    }
    false
}

async fn load_skill_from_dir(skill_dir: &Path, source: CommandSource) -> Option<SkillFull> {
    if !skill_md_exists_case_sensitive(skill_dir).await {
        return None;
    }
    let skill_md = skill_dir.join("SKILL.md");
    let metadata = tokio::fs::metadata(&skill_md).await.ok()?;
    if metadata.len() > MAX_FILE_SIZE {
        tracing::warn!("Skipping SKILL.md > 100KB: {:?}", skill_md);
        return None;
    }
    let content = match tokio::fs::read_to_string(&skill_md).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Failed to read SKILL.md {:?}: {}", skill_md, e);
            return None;
        }
    };
    parse_skill_full(&content, skill_dir, &skill_md, source)
}

async fn load_skill_index_only(skill_dir: &Path, source: CommandSource) -> Option<SkillIndex> {
    if !skill_md_exists_case_sensitive(skill_dir).await {
        return None;
    }
    let skill_md = skill_dir.join("SKILL.md");
    let mut file = match tokio::fs::File::open(&skill_md).await {
        Ok(f) => f,
        Err(_) => return None,
    };
    let mut buf = vec![0u8; SKILL_INDEX_READ_BYTES];
    let n = match file.read(&mut buf).await {
        Ok(n) => n,
        Err(_) => return None,
    };
    let header = String::from_utf8_lossy(&buf[..n]);
    parse_skill_index(&header, skill_dir, &skill_md, source)
}

async fn scan_skills_dir(skills_dir: &Path) -> Vec<PathBuf> {
    let mut skill_dirs = Vec::new();
    let mut entries = match tokio::fs::read_dir(skills_dir).await {
        Ok(e) => e,
        Err(_) => return skill_dirs,
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.is_dir() {
            skill_dirs.push(path);
        }
    }
    skill_dirs.sort();
    skill_dirs
}

pub async fn load_skill_indices(ext_dirs: &ExtDirs) -> Vec<SkillIndex> {
    let mut seen: std::collections::HashMap<String, SkillIndex> = std::collections::HashMap::new();
    for dir in ext_dirs.all_dirs_in_order() {
        let skills_dir = dir.join("skills");
        let source = source_for_dir(dir, &ext_dirs.global_dirs, &ext_dirs.installed_dirs);
        let skill_dirs = scan_skills_dir(&skills_dir).await;
        for skill_dir in skill_dirs {
            if let Some(index) = load_skill_index_only(&skill_dir, source.clone()).await {
                seen.insert(index.name.clone(), index);
            }
        }
    }
    let mut result: Vec<SkillIndex> = seen.into_values().collect();
    result.sort_by(|a, b| a.name.cmp(&b.name));
    result
}

pub async fn load_skill_full(ext_dirs: &ExtDirs, name: &str) -> Option<SkillFull> {
    if let Err(e) = validate_skill_id(name) {
        tracing::warn!("Invalid skill name '{}': {}", name, e);
        return None;
    }
    let mut found: Option<SkillFull> = None;
    for dir in ext_dirs.all_dirs_in_order() {
        let skills_dir = dir.join("skills");
        let source = source_for_dir(dir, &ext_dirs.global_dirs, &ext_dirs.installed_dirs);
        let candidate = skills_dir.join(name);
        let candidate_canon = match tokio::fs::canonicalize(&candidate).await {
            Ok(p) => dunce::simplified(&p).to_path_buf(),
            Err(_) => continue,
        };
        let skills_dir_canon = match tokio::fs::canonicalize(&skills_dir).await {
            Ok(p) => dunce::simplified(&p).to_path_buf(),
            Err(_) => continue,
        };
        if !candidate_canon.starts_with(&skills_dir_canon) {
            tracing::warn!("Skill path escapes skills directory: {:?}", candidate_canon);
            continue;
        }
        #[cfg(unix)]
        {
            match tokio::fs::symlink_metadata(&candidate).await {
                Ok(meta) if meta.file_type().is_symlink() => {
                    tracing::warn!("Rejecting symlink skill directory: {:?}", candidate);
                    continue;
                }
                _ => {}
            }
        }
        if let Some(full) = load_skill_from_dir(&candidate_canon, source).await {
            if full.index.name == name {
                found = Some(full);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_load_skill_valid() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills").join("my_skill");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();

        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: my_skill\ndescription: A useful skill\nargument-hint: \"<arg>\"\nallowed-tools:\n  - search\nmodel: gpt-4o\ncontext: fork\nuser-invocable: true\n---\nDo something useful with $ARGUMENTS",
        )
        .await
        .unwrap();

        let source = CommandSource::GlobalRefact;
        let result = load_skill_from_dir(&skill_dir, source).await;
        assert!(result.is_some());
        let full = result.unwrap();
        assert_eq!(full.index.name, "my_skill");
        assert_eq!(full.index.description, "A useful skill");
        assert!(full.index.user_invocable);
        assert_eq!(full.argument_hint, "<arg>");
        assert_eq!(full.allowed_tools, vec!["search"]);
        assert_eq!(full.model, Some("gpt-4o".to_string()));
        assert_eq!(full.context, Some("fork".to_string()));
        assert_eq!(full.body, "Do something useful with $ARGUMENTS");
    }

    #[tokio::test]
    async fn test_load_skill_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills").join("minimal");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();

        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: minimal\ndescription: Minimal skill\n---\nBody",
        )
        .await
        .unwrap();

        let full = load_skill_from_dir(&skill_dir, CommandSource::GlobalRefact)
            .await
            .unwrap();
        assert!(full.index.user_invocable);
        assert!(full.model.is_none());
        assert!(full.context.is_none());
        assert!(full.agent.is_none());
        assert!(full.allowed_tools.is_empty());
    }

    #[tokio::test]
    async fn test_load_skill_indices_precedence() {
        let global_tmp = tempfile::tempdir().unwrap();
        let project_tmp = tempfile::tempdir().unwrap();

        for (root, desc) in &[
            (global_tmp.path(), "Global version"),
            (project_tmp.path(), "Project version"),
        ] {
            let dir = root.join("skills").join("shared_skill");
            tokio::fs::create_dir_all(&dir).await.unwrap();
            tokio::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: shared_skill\ndescription: {}\n---\nBody", desc),
            )
            .await
            .unwrap();
        }

        let ext_dirs = ExtDirs {
            global_dirs: vec![global_tmp.path().to_path_buf()],
            installed_dirs: vec![],
            project_dirs: vec![project_tmp.path().to_path_buf()],
        };
        let indices = load_skill_indices(&ext_dirs).await;
        assert_eq!(indices.len(), 1);
        assert_eq!(indices[0].description, "Project version");
    }

    #[tokio::test]
    async fn test_load_skill_full_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills").join("finder");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();
        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: finder\ndescription: Find stuff\n---\nSearch for $ARGUMENTS",
        )
        .await
        .unwrap();

        let ext_dirs = ExtDirs {
            global_dirs: vec![tmp.path().to_path_buf()],
            installed_dirs: vec![],
            project_dirs: vec![],
        };
        let full = load_skill_full(&ext_dirs, "finder").await;
        assert!(full.is_some());
        assert_eq!(full.unwrap().index.name, "finder");
    }

    #[tokio::test]
    async fn test_skill_index_only_no_body() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills").join("large_skill");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();

        let body = "x".repeat(50 * 1024);
        let content = format!(
            "---\nname: large_skill\ndescription: Large body skill\n---\n{}",
            body
        );
        tokio::fs::write(skill_dir.join("SKILL.md"), &content)
            .await
            .unwrap();

        let index = load_skill_index_only(&skill_dir, CommandSource::GlobalRefact).await;
        assert!(index.is_some());
        let index = index.unwrap();
        assert_eq!(index.name, "large_skill");
        assert_eq!(index.description, "Large body skill");
        assert!(index.user_invocable);
    }

    #[tokio::test]
    async fn test_load_skill_name_dir_mismatch_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills").join("foo");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();
        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: bar\ndescription: Mismatched name\n---\nBody",
        )
        .await
        .unwrap();

        let source = CommandSource::GlobalRefact;
        let result = load_skill_from_dir(&skill_dir, source).await;
        assert!(result.is_none(), "name/dir mismatch should be rejected");

        let ext_dirs = ExtDirs {
            global_dirs: vec![tmp.path().to_path_buf()],
            installed_dirs: vec![],
            project_dirs: vec![],
        };
        let indices = load_skill_indices(&ext_dirs).await;
        assert!(
            indices.is_empty(),
            "mismatched skill should not appear in indices"
        );
    }
}
