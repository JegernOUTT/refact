#[cfg(test)]
use std::path::PathBuf;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use serde_json::{json, Value};
use refact_python_kernel::{hostfs::MAX_CAPTURE_FILE_BYTES, protocol::WriteOriginal};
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
    names: &BTreeMap<String, String>,
    run_dir: &Path,
) -> Result<Vec<Value>, String> {
    let record = FileRecord {
        writes: writes.clone(),
        originals: captures.clone(),
        moved: names
            .iter()
            .map(|(now, first)| (first.clone(), now.clone()))
            .collect(),
        firsts: names
            .iter()
            .map(|(now, first)| (now.clone(), Some(first.clone())))
            .collect(),
    };
    let (files, spilled) = record.files(run_dir, 256 * 1024, |_| true).await?;
    spilled.map(|()| files)
}

/// What a run did to files, by what was there before it and what is there now. The kernel names
/// them as they are called at the moment, so everything is kept by its first and its present name.
#[derive(Default)]
pub(crate) struct FileRecord {
    /// The size of the last write, by the present name.
    writes: BTreeMap<String, u64>,
    /// What was there before the run, by the name of that time.
    originals: BTreeMap<String, WriteOriginal>,
    /// The present name of everything that moved by itself, by its first one.
    moved: BTreeMap<String, String>,
    /// The other way round. What the run made has none.
    firsts: BTreeMap<String, Option<String>>,
}

impl FileRecord {
    /// What the kernel found at this path before it changed something there.
    pub fn captured(&mut self, path: String, original: WriteOriginal) {
        if let Some(first) = self.first(&path) {
            self.originals.entry(first).or_insert(original);
        }
    }

    pub fn wrote(&mut self, op: &str, path: String, bytes: u64) {
        match op {
            "Path.unlink" | "Path.rmdir" => self.forget(&path),
            "Path.mkdir" => {
                self.firsts.insert(path.clone(), None);
            }
            _ => {}
        }
        self.writes.insert(path, bytes);
    }

    pub fn renamed(&mut self, from: String, to: String) {
        let first = self.first(&from);
        let writes = take(&mut self.writes, &from);
        let mut firsts = take(&mut self.firsts, &from);
        firsts.retain(|(rest, _)| !rest.is_empty());
        firsts.push((String::new(), first));
        self.forget(&to);
        for (rest, bytes) in writes {
            self.writes.insert(to.clone() + &rest, bytes);
        }
        for (rest, first) in firsts {
            let now = to.clone() + &rest;
            if let Some(first) = &first {
                self.moved.insert(first.clone(), now.clone());
            }
            self.firsts.insert(now, first);
        }
    }

    /// What was at this path is gone.
    fn forget(&mut self, path: &str) {
        take(&mut self.writes, path);
        for (_, first) in take(&mut self.firsts, path) {
            first.and_then(|first| self.moved.remove(&first));
        }
    }

    pub fn paths(&self) -> BTreeSet<&String> {
        self.writes.keys().chain(self.originals.keys()).collect()
    }

    /// What this file or folder was called before the run. `None` if the run made it.
    fn first(&self, path: &str) -> Option<String> {
        let first = match closest(&self.firsts, path) {
            Some((name, rest)) => join(name.as_ref()?, rest),
            // Something else had this name, and has it no more.
            None if closest(&self.moved, path).is_some() => return None,
            None => path.to_owned(),
        };
        (!self.is_new(&first)).then_some(first)
    }

    fn now(&self, first: &str) -> Option<String> {
        closest(&self.moved, first).map(|(name, rest)| join(name, rest))
    }

    fn is_new(&self, first: &str) -> bool {
        matches!(self.originals.get(first), Some(WriteOriginal::Missing))
    }

    /// Where case does not count, a file is still found by a name of which only that changed.
    fn is_respelled(&self, first: &str, now: &str) -> bool {
        first.to_lowercase() == now.to_lowercase() && !self.is_new(now)
    }

    /// The present names of the folders and of the files that moved, by their first ones. A file
    /// counts only if no other has its first name now.
    async fn moves(&self) -> [BTreeMap<&String, String>; 2] {
        let [mut folders, mut files] = [BTreeMap::new(), BTreeMap::new()];
        for first in self.moved.keys().chain(self.originals.keys()) {
            let now = self.now(first).filter(|now| now != first);
            let Some(now) = now.filter(|now| self.first(now).as_ref() == Some(first)) else {
                continue;
            };
            let was_file = self.originals.contains_key(first);
            let is_respelled = self.is_respelled(first, &now);
            match content(Path::new(&now), false).await {
                Content::Missing => {}
                Content::Folder => {
                    folders.insert(first, now);
                }
                _ if was_file && (is_respelled || !is_file(first).await) => {
                    files.insert(first, now);
                }
                _ => {}
            }
        }
        [folders, files]
    }

    /// `None` when nobody looked, as for folders.
    async fn before(&self, path: &str) -> Option<Content> {
        if let Some(original) = self.originals.get(path) {
            return Some(content_of(original).await);
        }
        if self.moved.contains_key(path) {
            return Some(Content::Folder);
        }
        for folder in Path::new(path).ancestors().skip(1) {
            let name = folder.to_str()?;
            if self.originals.contains_key(name) {
                // It was no folder then.
                return Some(Content::Missing);
            }
            if self.moved.contains_key(name) {
                let now = self.now(path)?;
                let is_there = self.first(&now).as_deref() == Some(path);
                if !is_there || self.writes.contains_key(&now) {
                    return Some(Content::Missing);
                }
                return Some(content(Path::new(&now), true).await);
            }
            if self.firsts.contains_key(name) {
                // Only an empty folder can be replaced, and the kernel saw how it became empty.
                return Some(Content::Missing);
            }
        }
        None
    }

    /// The rows, and whether the diffs that they have no room for could be written to `run_dir`.
    pub async fn files(
        &self,
        run_dir: &Path,
        mut budget: usize,
        visible: impl Fn(&String) -> bool,
    ) -> Result<(Vec<Value>, Result<(), String>), String> {
        let mut files = Vec::new();
        let mut spilled = Ok(());
        let [folders, moves] = self.moves().await;
        for (first, now) in &folders {
            let chunk = DiffChunk {
                file_name: first.to_string(),
                file_name_rename: Some(now.clone()),
                file_action: "rename".into(),
                ..Default::default()
            };
            files.push(json!({"path":first,"bytes":0,"diffs":[chunk],"note":null,"action":"renamed","renamed_to":now,"folder":true}));
        }
        for path in self.paths() {
            let to = moves.get(path);
            let first = self.first(path);
            let before = self.before(path).await;
            if let Some(first) = &first {
                let is_told = [&folders, &moves]
                    .iter()
                    .any(|told| told.get(first) == Some(path));
                // Unless it took the place of something else.
                let is_free = matches!(before, None | Some(Content::Missing));
                let is_same = self.is_respelled(first, path) && is_file(first).await;
                if is_told && (is_free || is_same) {
                    continue;
                }
            }
            let reads = match &before {
                Some(Content::Text(_)) => true,
                None | Some(Content::Missing | Content::Folder | Content::Bytes(_)) => to.is_none(),
                _ => false,
            };
            let now = content(Path::new(to.unwrap_or(path)), reads).await;
            let action = match (&before, &now) {
                _ if to.is_some() => Some("renamed"),
                (Some(Content::Missing), Content::Missing)
                | (Some(Content::Folder), Content::Missing | Content::Folder) => continue,
                // Folders are listed, but are no change of a file.
                (Some(Content::Missing), Content::Folder)
                | (None, Content::Missing | Content::Folder) => None,
                (None | Some(Content::Missing | Content::Folder), _) => Some("created"),
                // The kernel saw the end of every file that has none. This one is with its folder.
                (_, Content::Missing | Content::Folder) if !self.originals.contains_key(path) => {
                    continue
                }
                (_, Content::Missing | Content::Folder) => Some("deleted"),
                (Some(before), now) if before.is(now) => None,
                _ => Some("modified"),
            };
            if action.is_none() && !self.writes.contains_key(path) {
                continue;
            }
            let mut chunks = match (before, now) {
                (Some(Content::Text(before)), Content::Text(now)) => {
                    compare(to.unwrap_or(path), &before, &now)
                }
                (None | Some(Content::Missing | Content::Folder), Content::Text(text)) => {
                    vec![DiffChunk {
                        file_name: path.clone(),
                        file_action: "add".into(),
                        line1: 1,
                        line2: 1,
                        lines_add: text,
                        ..Default::default()
                    }]
                }
                (Some(Content::Text(text)), Content::Missing | Content::Folder) => {
                    vec![DiffChunk {
                        file_name: path.clone(),
                        file_action: "remove".into(),
                        line1: 1,
                        line2: text.lines().count() + 1,
                        lines_remove: text,
                        ..Default::default()
                    }]
                }
                _ => vec![],
            };
            if let Some(to) = to {
                if chunks.is_empty() {
                    chunks.push(DiffChunk::default());
                }
                for chunk in &mut chunks {
                    chunk.file_name = path.clone();
                    chunk.file_name_rename = Some(to.clone());
                    chunk.file_action = "rename".into();
                }
            }
            let bytes = match self.writes.get(path) {
                Some(bytes) if first.as_ref() == Some(path) => *bytes,
                _ => size(path).await,
            };
            let encoded = serde_json::to_vec(&chunks).map_err(|e| e.to_string())?;
            let mut note = Value::Null;
            let inline = visible(path) && to.is_none_or(&visible);
            let diffs = if chunks.is_empty() {
                json!([])
            } else if inline && encoded.len() <= budget {
                budget -= encoded.len();
                json!(chunks)
            } else {
                let name = format!("diff-{}.json", files.len());
                note = json!(format!("Diff is in the run directory: {name}"));
                if spilled.is_ok() {
                    spilled = super::workspace::atomic_write(&run_dir.join(name), &encoded).await;
                }
                json!([])
            };
            let mut file =
                json!({"path":path,"bytes":bytes,"diffs":diffs,"note":note,"action":action});
            if let Some(to) = to {
                file["renamed_to"] = json!(to);
            }
            files.push(file);
        }
        files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        Ok((files, spilled))
    }
}

/// The entry for a path or for the closest folder that it is in, and the rest of the path.
fn closest<'a, T>(names: &'a BTreeMap<String, T>, path: &'a str) -> Option<(&'a T, &'a Path)> {
    let path = Path::new(path);
    path.ancestors().find_map(|folder| {
        let name = names.get(folder.to_str()?)?;
        Some((name, path.strip_prefix(folder).ok()?))
    })
}

fn join(name: &str, rest: &Path) -> String {
    if rest.as_os_str().is_empty() {
        return name.to_owned();
    }
    Path::new(name).join(rest).to_string_lossy().into_owned()
}

/// Takes out what is known of a path and of everything in it, by the rest of the name.
fn take<T>(map: &mut BTreeMap<String, T>, path: &str) -> Vec<(String, T)> {
    let inside = format!("{path}{}", std::path::MAIN_SEPARATOR);
    let names = map.range(inside.clone()..).map(|(name, _)| name);
    let names = names.take_while(|name| name.starts_with(&inside));
    let names: Vec<_> = names.cloned().chain([path.to_owned()]).collect();
    let taken = names.into_iter().filter_map(|name| {
        let value = map.remove(&name)?;
        Some((name[path.len()..].to_owned(), value))
    });
    taken.collect()
}

enum Content {
    Missing,
    Text(String),
    /// Not text.
    Bytes(Vec<u8>),
    Folder,
    /// A link, or no regular file: nothing behind it is read.
    Link,
    /// It is there, and nobody looked inside.
    Unknown,
}

impl Content {
    fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(this), Self::Text(other)) => this == other,
            (Self::Bytes(this), Self::Bytes(other)) => this == other,
            _ => false,
        }
    }
}

async fn content_of(original: &WriteOriginal) -> Content {
    match original {
        WriteOriginal::Missing => Content::Missing,
        WriteOriginal::File {
            capture_path,
        } => match content(Path::new(capture_path), true).await {
            Content::Missing => Content::Unknown,
            content => content,
        },
        WriteOriginal::TooLarge => Content::Unknown,
        WriteOriginal::Link => Content::Link,
    }
}

async fn content(path: &Path, read: bool) -> Content {
    use std::io::ErrorKind;
    use tokio::io::AsyncReadExt;
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Content::Missing
        }
        Err(_) => return Content::Unknown,
    };
    if meta.is_dir() {
        return Content::Folder;
    }
    if !meta.is_file() {
        return Content::Link;
    }
    if !read || meta.len() > MAX_CAPTURE_FILE_BYTES {
        return Content::Unknown;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    let mut bytes = Vec::new();
    let Ok(mut file) = options.open(path).await else {
        return Content::Unknown;
    };
    if file.read_to_end(&mut bytes).await.is_err() {
        return Content::Unknown;
    }
    if bytes.contains(&0) {
        return Content::Bytes(bytes);
    }
    String::from_utf8(bytes).map_or_else(|e| Content::Bytes(e.into_bytes()), Content::Text)
}

async fn is_file(path: &str) -> bool {
    let content = content(Path::new(path), false).await;
    !matches!(content, Content::Missing | Content::Folder)
}

async fn size(path: &str) -> u64 {
    let meta = tokio::fs::symlink_metadata(path).await.ok();
    meta.filter(|meta| meta.is_file())
        .map_or(0, |meta| meta.len())
}

/// Comparing takes four bytes for every pair of lines, so a text of which more than this has changed
/// is one change from the first different line to the last.
const COMPARED_PAIRS: usize = 64 * 1024 * 1024;

fn compare(path: &str, before: &String, after: &String) -> Vec<DiffChunk> {
    let old: Vec<_> = before.lines().collect();
    let new: Vec<_> = after.lines().collect();
    let same = |(old, new): &(&&str, &&str)| old == new;
    let head = old.iter().zip(&new).take_while(same).count();
    let (old, new) = (&old[head..], &new[head..]);
    let tail = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(same)
        .count();
    let (gone, came) = (&old[..old.len() - tail], &new[..new.len() - tail]);
    if gone.len().saturating_mul(came.len()) <= COMPARED_PAIRS {
        return crate::tools::file_edit::auxiliary::convert_edit_to_diffchunks(
            path.into(),
            before,
            after,
        )
        .unwrap_or_default();
    }
    let text = |lines: &[&str]| {
        lines
            .iter()
            .flat_map(|line| [line, "\n"])
            .collect::<String>()
    };
    vec![DiffChunk {
        file_name: path.into(),
        file_action: "edit".into(),
        line1: head + 1,
        line2: head + gone.len() + 1,
        lines_remove: text(gone),
        lines_add: text(came),
        ..Default::default()
    }]
}

#[cfg(test)]
#[path = "run_output_random_tests.rs"]
mod random_tests;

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
        let [path, larger] =
            ["large", "larger"].map(|name| temp.path().join(name).to_string_lossy().into_owned());
        let text = "x".repeat(MAX_CAPTURE_FILE_BYTES as usize - 1) + "\n";
        let mut record = FileRecord::default();
        for (path, text) in [(path, text.clone()), (larger, text.clone() + "\n")] {
            tokio::fs::write(&path, &text).await.unwrap();
            record.captured(path.clone(), WriteOriginal::Missing);
            record.wrote("Path.write_text", path, text.len() as u64);
        }
        let (files, spilled) = record
            .files(temp.path(), 256 * 1024, |_| true)
            .await
            .unwrap();
        spilled.unwrap();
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
        // Of a changed file of this size the kernel keeps no original, either.
        let larger = json!({"path": files[1]["path"], "bytes": text.len() + 1, "diffs": [],
            "note": null, "action": "created"});
        assert_eq!(files[1], larger);

        let nowhere = temp.path().join("missing");
        let (rows, spilled) = record.files(&nowhere, 256 * 1024, |_| true).await.unwrap();
        assert_eq!(rows, files);
        assert!(spilled.is_err());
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
        let names = BTreeMap::from([(
            temp.path()
                .join("destination")
                .to_string_lossy()
                .into_owned(),
            temp.path().join("renamed").to_string_lossy().into_owned(),
        )]);
        let files = written_files(&writes, &captures, &names, temp.path())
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
        // Also what is not shown is said.
        for (name, action) in [
            ("modified", "modified"),
            ("deleted", "deleted"),
            ("renamed", "renamed"),
            ("binary", "modified"),
            ("large", "modified"),
        ] {
            assert_eq!(find(name)["action"], action, "{name}");
        }
    }

    /// Where the file system ignores case, both names lead to the file.
    #[tokio::test]
    async fn a_name_in_another_case_is_a_move() {
        let temp = tempfile::tempdir().unwrap();
        let [first, now, original] = ["readme", "README", "original"].map(|name| {
            let path = temp.path().join(name);
            std::fs::write(&path, "text\n").unwrap();
            path.to_string_lossy().into_owned()
        });
        let capture = WriteOriginal::File {
            capture_path: original,
        };
        let captures = BTreeMap::from([(first.clone(), capture.clone()), (now.clone(), capture)]);
        let writes = BTreeMap::from([(first.clone(), 0), (now.clone(), 0)]);
        let names = BTreeMap::from([(now.clone(), first.clone())]);
        let files = written_files(&writes, &captures, &names, temp.path())
            .await
            .unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0]["path"], first);
        assert_eq!(files[0]["renamed_to"], now);
        assert_eq!(files[0]["diffs"][0]["file_action"], "rename");
    }

    /// Does the steps, and reports them as the kernel does.
    fn play(root: &Path, originals: &Path, steps: &str) -> FileRecord {
        let mut record = FileRecord::default();
        let mut seen = BTreeSet::new();
        let mut copies = (0..).map(|n: u32| originals.join(n.to_string()));
        let text = |path: &Path| path.to_string_lossy().into_owned();
        for step in steps.split(", ") {
            let (op, names) = step.split_once(' ').unwrap();
            let paths: Vec<_> = names.split(' ').map(|name| root.join(name)).collect();
            for path in &paths {
                if op == "rmdir" || path.is_dir() || !seen.insert(path.clone()) {
                    continue;
                }
                let copy = copies.next().unwrap();
                let original = match std::fs::copy(path, &copy) {
                    Ok(_) => WriteOriginal::File {
                        capture_path: text(&copy),
                    },
                    Err(_) => WriteOriginal::Missing,
                };
                record.captured(text(path), original);
            }
            let path = &paths[0];
            let (op, done) = match op {
                "write" => ("Path.write_text", std::fs::write(path, step)),
                "rm" => ("Path.unlink", std::fs::remove_file(path)),
                "mkdir" => ("Path.mkdir", std::fs::create_dir(path)),
                "rmdir" => ("Path.rmdir", std::fs::remove_dir(path)),
                _ => ("Path.rename", std::fs::rename(path, &paths[1])),
            };
            done.unwrap();
            if let Some(to) = paths.get(1) {
                if to.is_dir() {
                    let moved = |name: &Path, folder| name != folder && name.starts_with(folder);
                    seen.retain(|name| !moved(name, path) && !moved(name, to));
                }
                record.renamed(text(path), text(to));
                record.wrote(op, text(to), 0);
            }
            record.wrote(op, text(path), 0);
        }
        record
    }

    /// A slash marks a folder that moved.
    #[tokio::test]
    async fn only_names_from_before_and_after_a_run_are_told() {
        for (files, steps, expected) in [
            // Set aside, and built again.
            (
                "dist/a dist/b",
                "mv dist old, mkdir dist, write dist/a, write dist/new",
                "renamed dist -> old/, modified dist/a, created dist/new",
            ),
            ("d/a", "mv d e, write d", "renamed d -> e/, created d"),
            (
                "d/a",
                "mv d e, mkdir d, write d/new, mv d f",
                "renamed d -> e/, listed f, created f/new",
            ),
            // Exchanged.
            (
                "a/x b/x",
                "mv a t, mv b a, mv t b, write a/x",
                "renamed a -> b/, modified a/x, renamed b -> a/, modified b/x",
            ),
            (
                "d/x e/x",
                "write d/x, mv d old, mv e d, write d/x",
                "renamed d -> old/, modified d/x, renamed e -> d/, renamed e/x -> d/x, created old/x",
            ),
            // Another name in the middle.
            (
                "pkg/a pkg/b",
                "mv pkg tmp, write tmp/a, mv tmp pkg",
                "modified pkg/a",
            ),
            (
                "pkg/a pkg/b",
                "mv pkg tmp, write tmp/a, rm tmp/b, mv tmp lib",
                "renamed pkg -> lib/, renamed pkg/a -> lib/a, deleted pkg/b",
            ),
            (
                "pkg/a",
                "write pkg/a, mv pkg lib, write lib/a",
                "renamed pkg -> lib/, renamed pkg/a -> lib/a",
            ),
            (
                "pkg/a",
                "mv pkg/a pkg/b, mv pkg lib",
                "renamed pkg -> lib/, renamed pkg/a -> lib/b",
            ),
            (
                "pkg/a",
                "mv pkg lib, mv lib/a lib/b",
                "renamed pkg -> lib/, renamed pkg/a -> lib/b",
            ),
            (
                "a d/x",
                "mv a d/a, mv d e",
                "renamed a -> e/a, renamed d -> e/",
            ),
            // Made by the run.
            (
                "a",
                "mkdir tmp, write tmp/x, mv a tmp/a, mv tmp out",
                "renamed a -> out/a, listed out, created out/x",
            ),
            // Gone, and something else has the name.
            (
                "d/a",
                "mv d/a a, mv d e, rmdir e, mkdir e",
                "listed d, renamed d/a -> a, listed e",
            ),
            (
                "d/a e/a",
                "rm d/a, mv e d, write d/a, write d/new",
                "modified d/a, created d/new, renamed e -> d/, renamed e/a -> d/a",
            ),
            (
                "conf",
                "rm conf, mkdir conf, write conf/a",
                "deleted conf, created conf/a",
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let [root, originals] = ["project", "originals"].map(|name| temp.path().join(name));
            std::fs::create_dir(&originals).unwrap();
            for name in files.split(' ') {
                let path = root.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, name).unwrap();
            }
            let record = play(&root, &originals, steps);
            let (rows, _) = record
                .files(&originals, 256 * 1024, |_| true)
                .await
                .unwrap();
            let name = |path: &Value| {
                let path = Path::new(path.as_str().unwrap());
                let name = path.strip_prefix(&root).unwrap().to_string_lossy();
                name.replace('\\', "/")
            };
            let mut told = Vec::new();
            for row in &rows {
                let path = name(&row["path"]);
                let now = row.get("renamed_to").map(&name);
                let mut line = format!("{} {path}", row["action"].as_str().unwrap_or("listed"));
                if let Some(now) = &now {
                    line += &format!(" -> {now}");
                }
                if row["folder"] == true {
                    line.push('/');
                } else if !row["action"].is_null() {
                    let was = files.split(' ').find(|name| *name == path);
                    let is = std::fs::read_to_string(root.join(now.unwrap_or(path)));
                    let (was, is) = (was.unwrap_or_default(), is.unwrap_or_default());
                    let texts = if was == is { ("", "") } else { (was, &*is) };
                    let [removed, added] = ["lines_remove", "lines_add"]
                        .map(|key| row["diffs"][0][key].as_str().unwrap().trim_end());
                    assert_eq!((removed, added), texts, "{steps}: {row:#}");
                }
                told.push(line);
            }
            assert_eq!(told.join(", "), expected, "{steps}");
        }
    }

    #[test]
    fn a_text_that_changed_all_over_is_one_change() {
        let text = |word: &str, lines: usize| {
            let changed: String = (0..lines).map(|n| format!("{word} {n}\n")).collect();
            format!("head\n{changed}tail\n")
        };
        let lines = 9000;
        assert!(lines * lines > COMPARED_PAIRS);
        let chunks = compare("/w/a.csv", &text("old", lines), &text("new", lines));
        let [chunk] = chunks.as_slice() else {
            panic!("{} chunks", chunks.len());
        };
        assert_eq!((chunk.line1, chunk.line2), (2, lines + 2));
        assert!(chunk.lines_remove.starts_with("old 0\n"));
        assert!(chunk.lines_remove.ends_with("old 8999\n"));
        assert_eq!(chunk.lines_add.lines().count(), lines);
        // As fine as before where that is possible.
        let far_apart = |first: &str, last: &str| format!("{first}\nsame\n{last}\n");
        let chunks = compare("/w/a", &far_apart("a", "b"), &far_apart("A", "B"));
        assert_eq!(chunks.len(), 2);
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
        let names = BTreeMap::from([(dst.clone(), src.clone())]);
        let files = written_files(&writes, &captures, &names, temp.path())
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
