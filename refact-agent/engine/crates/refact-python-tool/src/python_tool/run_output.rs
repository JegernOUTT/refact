#[cfg(test)]
use std::path::PathBuf;
use std::{collections::BTreeMap, path::Path};
use serde_json::{json, Value};
use refact_python_kernel::protocol::WriteOriginal;
use crate::call_validation::DiffChunk;

/// Use a single display spelling for a read already authorized by the kernel. Do not
/// canonicalize here: the file or an ancestor could have changed since it was read.
pub(crate) fn reported_read_path(path: String) -> String {
    #[cfg(windows)]
    {
        // Fs events already carry a lossy string. Do not infer a new alias when a
        // replacement character may stand for a non-Unicode path component.
        if path.contains('\u{fffd}') {
            return path;
        }
        let original = Path::new(&path);
        let plain = dunce::simplified(original);
        if plain != original && plain.is_absolute() {
            // Also keep DOS device spellings not covered by dunce's reserved-name list.
            let has_device_name = plain.components().any(|part| {
                let std::path::Component::Normal(name) = part else {
                    return false;
                };
                let stem = name
                    .to_str()
                    .and_then(|name| name.split('.').next())
                    .unwrap_or_default();
                let stem = stem.trim_end_matches(' ');
                [
                    "CONIN$", "CONOUT$", "COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³",
                ]
                .iter()
                .any(|device| stem.eq_ignore_ascii_case(device))
            });
            if !has_device_name {
                return plain.to_string_lossy().into_owned();
            }
        }
    }
    path
}

#[cfg(test)]
async fn bounded_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    bounded_files_if_complete(root)
        .await?
        .ok_or_else(|| "Python data file enumeration limit exceeded".into())
}

#[cfg(test)]
async fn bounded_files_if_complete(root: &Path) -> Result<Option<Vec<PathBuf>>, String> {
    let mut files = Vec::new();
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    let mut visits = 0usize;
    while let Some((path, depth)) = pending.pop() {
        visits += 1;
        if visits > 10000 || depth > 4 {
            return Ok(None);
        }
        let meta = tokio::fs::symlink_metadata(&path)
            .await
            .map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || is_reparse_point(&meta) {
            return Err(format!(
                "Linked Python data path refused: {}",
                path.display()
            ));
        }
        if meta.is_file() {
            files.push(path);
        } else if meta.is_dir() {
            let mut entries = tokio::fs::read_dir(&path)
                .await
                .map_err(|e| e.to_string())?;
            while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
                if visits + pending.len() >= 10000 {
                    return Ok(None);
                }
                pending.push((entry.path(), depth + 1));
            }
        } else {
            return Err(format!(
                "Non-regular Python data path refused: {}",
                path.display()
            ));
        }
    }
    files.sort();
    Ok(Some(files))
}

#[cfg(test)]
use refact_lsp::python_tool::run_output::is_reparse_point;

#[cfg(test)]
pub async fn run_data_files(run_dir: &Path) -> Result<Vec<PathBuf>, String> {
    bounded_files(run_dir).await
}

#[cfg(test)]
pub async fn written_files(
    writes: &BTreeMap<String, u64>,
    captures: &BTreeMap<String, WriteOriginal>,
    renames: &BTreeMap<String, String>,
    run_dir: &Path,
) -> Result<Vec<Value>, String> {
    written_files_budget(writes, captures, renames, run_dir, 256 * 1024).await
}
pub async fn written_files_budget(
    writes: &BTreeMap<String, u64>,
    captures: &BTreeMap<String, WriteOriginal>,
    renames: &BTreeMap<String, String>,
    run_dir: &Path,
    budget: usize,
) -> Result<Vec<Value>, String> {
    let (files, spilled) =
        collect_written_files(writes, captures, renames, budget, |_| true).await?;
    for (name, bytes) in spilled {
        super::workspace::atomic_write(&run_dir.join(name), &bytes).await?;
    }
    Ok(files)
}

pub(crate) async fn collect_written_files(
    writes: &BTreeMap<String, u64>,
    captures: &BTreeMap<String, WriteOriginal>,
    renames: &BTreeMap<String, String>,
    mut budget: usize,
    visible: impl Fn(&String) -> bool,
) -> Result<(Vec<Value>, Vec<(String, Vec<u8>)>), String> {
    let mut files = Vec::new();
    let mut spilled = Vec::new();

    for (path, bytes) in writes {
        if renames.values().any(|dst| dst == path) {
            continue;
        }
        let chunks = if let Some(dst) = renames.get(path) {
            let mut chunks = captured_diff(dst, captures.get(path)).await;
            for chunk in &mut chunks {
                chunk.file_name = path.clone();
                chunk.file_name_rename = Some(dst.clone());
                chunk.file_action = "rename".into();
            }
            if chunks.is_empty()
                && (entry_only(Path::new(dst)).await || text(Path::new(dst)).await.is_some())
            {
                chunks.push(DiffChunk {
                    file_name: path.clone(),
                    file_name_rename: Some(dst.clone()),
                    file_action: "rename".into(),
                    ..Default::default()
                });
            }
            chunks
        } else {
            captured_diff(path, captures.get(path)).await
        };
        let encoded = serde_json::to_vec(&chunks).map_err(|e| e.to_string())?;
        let mut note = Value::Null;
        let inline = visible(path) && renames.get(path).is_none_or(&visible);
        let diffs = if chunks.is_empty() {
            json!([])
        } else if inline && encoded.len() <= budget {
            budget -= encoded.len();
            json!(chunks)
        } else {
            let name = format!("diff-{}.json", files.len());
            note = json!(format!("Diff is in the run directory: {name}"));
            spilled.push((name, encoded));
            json!([])
        };
        files.push(json!({"path":path,"bytes":bytes,"diffs":diffs,"note":note}));
    }
    Ok((files, spilled))
}
/// An entry that is there but is not a regular file: a link or a folder changes as an entry,
/// and nothing behind it is read.
async fn entry_only(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|meta| !meta.is_file())
}
/// The complete text of a regular file; a link is never followed.
async fn text(path: &Path) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let meta = tokio::fs::symlink_metadata(path).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    let mut bytes = Vec::new();
    options
        .open(path)
        .await
        .ok()?
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}
async fn captured_diff(path: &str, original: Option<&WriteOriginal>) -> Vec<DiffChunk> {
    let path = Path::new(path);
    let before = match original {
        Some(WriteOriginal::Missing) => String::new(),
        Some(WriteOriginal::File {
            capture_path,
        }) => match text(Path::new(capture_path)).await {
            Some(s) => s,
            None => return vec![],
        },
        _ => return vec![],
    };
    let after = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_file() => match text(path).await {
            Some(s) => Some(s),
            None => return vec![],
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        _ => return vec![],
    };
    if matches!(original, Some(WriteOriginal::Missing)) {
        return vec![DiffChunk {
            file_name: path.to_string_lossy().into_owned(),
            file_action: "add".into(),
            line1: 1,
            line2: 1,
            lines_add: after.unwrap_or_default(),
            ..Default::default()
        }];
    }
    let Some(after) = after else {
        return vec![DiffChunk {
            file_name: path.to_string_lossy().into_owned(),
            file_action: "remove".into(),
            line1: 1,
            line2: before.lines().count() + 1,
            lines_remove: before,
            ..Default::default()
        }];
    };
    crate::tools::file_edit::auxiliary::convert_edit_to_diffchunks(
        path.to_path_buf(),
        &before,
        &after,
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_report_normalization_only_merges_safe_windows_aliases() {
        let plain = r"C:\project\notes.txt";
        let verbatim = r"\\?\C:\project\notes.txt";
        let report = |path: &str| reported_read_path(path.into());
        assert_eq!(report(plain), plain);
        assert_eq!(
            report(verbatim),
            if cfg!(windows) { plain } else { verbatim }
        );
        for distinct in [r"\\?\C:\project\Notes.txt", r"\\?\C:\other\notes.txt"] {
            assert_ne!(report(distinct), report(plain), "{distinct}");
        }

        let long = format!(r"\\?\C:\{}\{}\notes.txt", "a".repeat(125), "b".repeat(125));
        for verbatim_only in [
            r"\\?\C:notes.txt",
            r"\\?\C:\project\notes.txt.",
            r"\\?\C:\project\notes.txt ",
            r"\\?\C:\project\..\notes.txt",
            r"\\?\C:\project\CON.txt",
            r"\\?\C:\project\COM².txt",
            "\\\\?\\C:\\project\\notes\u{fffd}.txt",
            r"\\?\UNC\server\share\notes.txt",
            &long,
        ] {
            assert_eq!(report(verbatim_only), verbatim_only, "{verbatim_only}");
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn run_file_enumeration_rejects_links() {
        let temp = tempfile::tempdir().unwrap();
        let run_dir = temp.path().join("run");
        std::fs::create_dir(&run_dir).unwrap();
        let capture = run_dir.join("capture");
        assert!(run_data_files(&run_dir).await.unwrap().is_empty());

        #[cfg(unix)]
        std::os::unix::fs::symlink("missing", &capture).unwrap();
        #[cfg(windows)]
        {
            let target = temp.path().join("target");
            std::fs::create_dir(&target).unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&capture)
                .arg(&target)
                .status()
                .unwrap();
            assert!(status.success(), "junction setup must succeed");
        }

        let result = run_data_files(&run_dir).await;
        #[cfg(windows)]
        std::fs::remove_dir(&capture).unwrap();
        assert_eq!(
            result.unwrap_err(),
            format!("Linked Python data path refused: {}", capture.display())
        );
    }

    #[tokio::test]
    async fn large_written_diff_spills_without_losing_content() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("large").to_string_lossy().into_owned();
        let text = format!("{}end\n", "x".repeat(8 * 1024 * 1024));
        tokio::fs::write(&path, &text).await.unwrap();
        let writes = BTreeMap::from([(path.clone(), text.len() as u64)]);
        let captures = BTreeMap::from([(path, WriteOriginal::Missing)]);
        let files = written_files(&writes, &captures, &BTreeMap::new(), temp.path())
            .await
            .unwrap();
        assert_eq!(files[0]["diffs"], json!([]));
        assert_eq!(
            files[0]["note"],
            "Diff is in the run directory: diff-0.json"
        );
        let bytes = tokio::fs::read(temp.path().join("diff-0.json"))
            .await
            .unwrap();
        let diff: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(diff[0]["lines_add"], text);
    }

    #[tokio::test]
    async fn capture_diffs_cover_modified_deleted_renamed_binary_and_budget() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        tokio::fs::write(&original, "before\n").await.unwrap();
        let mut writes = BTreeMap::new();
        let mut captures = BTreeMap::new();
        for name in ["modified", "deleted", "renamed", "binary", "large"] {
            let path = temp.path().join(name).to_string_lossy().into_owned();
            writes.insert(path.clone(), 1);
            captures.insert(
                path,
                WriteOriginal::File {
                    capture_path: original.to_string_lossy().into_owned(),
                },
            );
        }
        tokio::fs::write(temp.path().join("modified"), "after\n")
            .await
            .unwrap();
        tokio::fs::write(temp.path().join("destination"), "after\n")
            .await
            .unwrap();
        tokio::fs::write(temp.path().join("binary"), [0, 1])
            .await
            .unwrap();
        tokio::fs::write(temp.path().join("large"), "x".repeat(300_000))
            .await
            .unwrap();
        let renames = BTreeMap::from([(
            temp.path().join("renamed").to_string_lossy().into_owned(),
            temp.path()
                .join("destination")
                .to_string_lossy()
                .into_owned(),
        )]);
        let files = written_files(&writes, &captures, &renames, temp.path())
            .await
            .unwrap();
        let find = |name: &str| {
            files
                .iter()
                .find(|f| f["path"].as_str().unwrap().ends_with(name))
                .unwrap()
        };
        assert_eq!(find("modified")["diffs"][0]["file_action"], "edit");
        assert_eq!(find("deleted")["diffs"][0]["file_action"], "remove");
        assert_eq!(find("renamed")["diffs"][0]["file_action"], "rename");
        assert!(find("binary")["diffs"].as_array().unwrap().is_empty());
        assert!(find("large")["diffs"].as_array().unwrap().is_empty());
        assert!(find("large")["note"]
            .as_str()
            .unwrap()
            .contains("run directory"));
    }
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;

    #[tokio::test]
    async fn a_renamed_or_written_link_is_an_entry_change_and_its_target_is_never_read() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("secret.txt");
        std::fs::write(&secret, "SECRET CONTENT\n").unwrap();
        let original = temp.path().join("original");
        std::fs::write(&original, "before\n").unwrap();
        let src = temp.path().join("src").to_string_lossy().into_owned();
        let dst = temp.path().join("dst");
        let created = temp.path().join("created");
        for link in [&dst, &created] {
            std::os::unix::fs::symlink(&secret, link).unwrap();
        }
        let dst = dst.to_string_lossy().into_owned();
        let created = created.to_string_lossy().into_owned();
        let writes = BTreeMap::from([(src.clone(), 1), (created.clone(), 0)]);
        let captures = BTreeMap::from([
            (
                src.clone(),
                WriteOriginal::File {
                    capture_path: original.to_string_lossy().into_owned(),
                },
            ),
            (created.clone(), WriteOriginal::Missing),
        ]);
        let renames = BTreeMap::from([(src.clone(), dst.clone())]);
        let files = written_files(&writes, &captures, &renames, temp.path())
            .await
            .unwrap();
        let text = serde_json::to_string(&files).unwrap();
        assert!(!text.contains("SECRET"), "{text}");
        let renamed = files.iter().find(|f| f["path"] == src.as_str()).unwrap();
        assert_eq!(renamed["diffs"].as_array().unwrap().len(), 1, "{text}");
        assert_eq!(renamed["diffs"][0]["file_action"], "rename");
        assert_eq!(renamed["diffs"][0]["file_name_rename"], dst.as_str());
        let written = files
            .iter()
            .find(|f| f["path"] == created.as_str())
            .unwrap();
        assert_eq!(written["diffs"], json!([]), "{text}");
    }
}
