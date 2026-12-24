//! Rendering inputs and contained linked-file reads.

use std::io::ErrorKind;
use std::path::Path;

use crate::file_io::{read_utf8, ReadError};

const MAX_LINKED_BYTES: u64 = 50 * 1024;

/// Read a portable relative path below the canonical directory supplied by the resolver.
pub async fn load_skill_linked_file(skill_dir: &Path, relative_path: &str) -> Option<String> {
    let relative_path = relative_path.trim();
    let relative_path = relative_path.strip_prefix("./").unwrap_or(relative_path);
    // Use portable relative paths. Backslashes and drive/stream prefixes must not
    // become traversal or device paths when a pack is copied to another platform.
    if relative_path.contains(['\\', ':', '\0'])
        || relative_path
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        tracing::warn!("Rejecting unsafe skill companion path: {relative_path}");
        return None;
    }
    #[cfg(any(test, feature = "test-support"))]
    crate::test_support::answer(&skill_dir.join(relative_path)).await;
    let base = tokio::fs::canonicalize(skill_dir).await.ok()?;
    let base = dunce::simplified(&base);
    if base != skill_dir {
        return None;
    }
    match read_utf8(base, Path::new(relative_path), MAX_LINKED_BYTES).await {
        Ok(content) => Some(content),
        Err(err) => {
            tracing::warn!(
                ?err,
                "Could not read skill companion file {relative_path:?}"
            );
            None
        }
    }
}

/// Read a companion file by its plain path components below a canonical directory. The error is
/// for the reader of the skill. No symbolic link is followed.
pub async fn read_linked_file(dir: &Path, relative: &Path) -> Result<String, String> {
    read_utf8(dir, relative, MAX_LINKED_BYTES)
        .await
        .map_err(|err| match err {
            ReadError::Io(err) if err.kind() == ErrorKind::NotFound => "it does not exist".into(),
            ReadError::Io(err) => format!("it cannot be opened ({err})"),
            ReadError::NotRegular => "it is not a regular file".into(),
            ReadError::TooLarge => format!("it is larger than {} KiB", MAX_LINKED_BYTES / 1024),
            ReadError::NotUtf8 => "it is not UTF-8 text".into(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_include_valid_path_works() {
        let tmp = tempfile::tempdir().unwrap();
        let templates_dir = tmp.path().join("templates");
        tokio::fs::create_dir_all(&templates_dir).await.unwrap();
        tokio::fs::write(templates_dir.join("foo.md"), "template content")
            .await
            .unwrap();

        let result = load_skill_linked_file(
            &dunce::canonicalize(tmp.path()).unwrap(),
            "templates/foo.md",
        )
        .await;
        assert_eq!(result, Some("template content".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_include_symlink_escape_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skill_dir");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();

        let secret_file = tmp.path().join("secret.txt");
        tokio::fs::write(&secret_file, "secret content")
            .await
            .unwrap();

        let symlink_path = skill_dir.join("link.md");
        std::os::unix::fs::symlink(&secret_file, &symlink_path).unwrap();

        let result =
            load_skill_linked_file(&dunce::canonicalize(&skill_dir).unwrap(), "link.md").await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_include_component_check_allows_valid() {
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::write(
            tmp.path().join("notes..md"),
            "content with double dots in name",
        )
        .await
        .unwrap();

        let result =
            load_skill_linked_file(&dunce::canonicalize(tmp.path()).unwrap(), "notes..md").await;
        assert_eq!(
            result,
            Some("content with double dots in name".to_string()),
            "notes..md should be allowed by component-based check (not a path component)"
        );
    }
}
