//! The engine's diff chunks as file diffs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::records::is_record;
use crate::update::{Block, FileDiff, Location, ToolContent};

use super::output::plain;
use super::wire::{count, flag, list, string, text};

#[derive(Clone)]
pub(super) struct Chunk {
    file: String,
    renamed_to: Option<String>,
    action: String,
    /// One-based, in the old file.
    line: u32,
    before: String,
    removed: String,
    added: String,
    after: String,
}

impl Chunk {
    pub fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.file)
            .chain(&self.renamed_to)
            .map(String::as_str)
    }

    pub fn read(value: &Value) -> Option<Self> {
        Some(Self {
            file: string(value, "file_name")?,
            renamed_to: string(value, "file_name_rename"),
            action: text(value, "file_action").to_owned(),
            line: super::wire::line(value, "line1").unwrap_or(1),
            before: text(value, "lines_before").to_owned(),
            removed: text(value, "lines_remove").to_owned(),
            added: text(value, "lines_add").to_owned(),
            after: text(value, "lines_after").to_owned(),
        })
    }

    fn without_text(file: &str, action: &str) -> Self {
        Self {
            file: file.to_owned(),
            renamed_to: None,
            action: action.to_owned(),
            line: 1,
            before: String::new(),
            removed: String::new(),
            added: String::new(),
            after: String::new(),
        }
    }

    fn fills_an_empty_file(&self) -> bool {
        self.line == 1 && self.before.is_empty() && self.removed.is_empty() && self.after.is_empty()
    }

    /// What it adds, as it is in the file. Where the engine compares a text with nothing, it takes
    /// the end of the last line for one more line. A script's own files come as they are.
    fn text(&self) -> &str {
        if self.action == "add" || !self.fills_an_empty_file() {
            return &self.added;
        }
        self.added.strip_suffix('\n').unwrap_or(&self.added)
    }
}

/// A file that a script changed without a tool.
pub(super) struct Written {
    pub path: PathBuf,
    /// Empty when there is no text to show, because the file is not text or too large.
    pub chunks: Vec<Chunk>,
    /// A folder that moved. Nobody says what was in it.
    pub folder: bool,
}

impl Written {
    /// Everything in the engine's record of a run that changed for certain. It also names what did
    /// not, for example folders.
    pub fn all(run: &Value) -> impl Iterator<Item = Self> + '_ {
        list(run, "files_written").iter().filter_map(|file| {
            let path = string(file, "path")?;
            let chunks = list(file, "diffs").iter().filter_map(Chunk::read);
            let mut chunks: Vec<_> = chunks.collect();
            let changed = match file.get("action") {
                Some(action) => !action.is_null(),
                // An older engine does not say.
                None => count(file, "bytes") > Some(0) || !chunks.is_empty(),
            };
            let without_text = match text(file, "action") {
                "deleted" => Some("remove"),
                "renamed" => Some("rename"),
                _ => None,
            };
            if let Some(action) = without_text.filter(|_| chunks.is_empty()) {
                chunks.push(Chunk {
                    renamed_to: string(file, "renamed_to"),
                    ..Chunk::without_text(&path, action)
                });
            }
            changed.then(|| Self {
                path: path.into(),
                chunks,
                folder: flag(file, "folder"),
            })
        })
    }

    pub fn names(&self) -> impl Iterator<Item = &Path> {
        let names = self.chunks.iter().flat_map(Chunk::names);
        std::iter::once(self.path.as_path()).chain(names.map(Path::new))
    }

    /// Whether its old or its new name is in the project, and not among Refact's own records.
    pub fn is_in(&self, root: &Path) -> bool {
        self.names().any(|path| {
            let inside = path.strip_prefix(root);
            inside.is_ok_and(|path| !is_record(path))
        })
    }
}

/// A file in the engine's records of what a script changed.
pub(super) struct Changed {
    pub path: PathBuf,
    pub renamed_to: Option<PathBuf>,
    pub removed: bool,
}

impl Changed {
    pub fn read(value: &Value) -> Option<Self> {
        Some(Self {
            path: string(value, "file_name")?.into(),
            renamed_to: string(value, "file_name_rename").map(PathBuf::from),
            removed: text(value, "file_action") == "remove",
        })
    }

    pub fn names(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(&self.path)
            .chain(&self.renamed_to)
            .map(PathBuf::as_path)
    }

    /// Its present name, if it still exists.
    pub fn now(&self) -> Option<&Path> {
        (!self.removed).then(|| self.renamed_to.as_deref().unwrap_or(&self.path))
    }
}

/// The names of the files that an edit tool says it changed.
pub(super) fn edited(output: &Value) -> impl Iterator<Item = String> + '_ {
    let changes = ["created", "modified", "deleted", "renamed"];
    list(output, "files")
        .iter()
        // Other tools list files that they only looked at.
        .filter(move |file| changes.contains(&text(file, "action")))
        .flat_map(|file| [string(file, "path"), string(file, "renamed_from")])
        .flatten()
}

/// A step of an `apply_patch`: what it does, and to which file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step<'a> {
    Write(&'a str),
    Edit(&'a str),
    Delete(&'a str),
    MoveTo(&'a str),
}

impl<'a> Step<'a> {
    /// As lenient as the engine: whoever allows a patch has to see every step of it.
    fn read(line: &'a str) -> Option<Self> {
        let after = |header| line.trim().strip_prefix(header).map(str::trim);
        after("*** Add File:")
            .map(Self::Write)
            .or_else(|| after("*** Update File:").map(Self::Edit))
            .or_else(|| after("*** Delete File:").map(Self::Delete))
            .or_else(|| after("*** Move to:").map(Self::MoveTo))
    }

    pub fn file(self) -> &'a str {
        match self {
            Self::Write(file) | Self::Edit(file) | Self::Delete(file) | Self::MoveTo(file) => file,
        }
    }
}

fn patch_lines(patch: &str) -> impl Iterator<Item = &str> {
    let is_open = |line: &&str| !line.trim().starts_with("*** End Patch");
    patch.lines().take_while(is_open)
}

pub(super) fn steps(patch: &str) -> impl Iterator<Item = Step<'_>> {
    patch_lines(patch).filter_map(Step::read)
}

/// What a patch would change, as far as it says itself. The lines between two hunks are unknown,
/// and the header of a hunk stands for them.
pub(super) fn proposed(root: &Path, patch: &str) -> Vec<ToolContent> {
    let mut content = Vec::new();
    let mut file: Option<FileDiff> = None;
    for line in patch_lines(patch) {
        let Some(step) = Step::read(line) else {
            if let Some(file) = &mut file {
                follow(file, line);
            }
            continue;
        };
        let path = root.join(step.file());
        if let (Step::MoveTo(_), Some(file)) = (step, &mut file) {
            let (from, to) = (relative(root, &file.path), relative(root, &path));
            content.push(plain(format!("Move `{from}` to `{to}`")));
            file.path = path;
            continue;
        }
        content.extend(file.take().map(ToolContent::Diff));
        if let Step::Delete(_) = step {
            content.push(plain(format!("Delete `{}`", relative(root, &path))));
        }
        file = Some(FileDiff {
            path,
            old_text: (!matches!(step, Step::Write(_))).then(String::new),
            new_text: String::new(),
            hunks: None,
        });
    }
    content.extend(file.map(ToolContent::Diff));
    content
}

/// Adds a line of a patch to both texts, or to the one it is about.
fn follow(file: &mut FileDiff, line: &str) {
    let is_first = file.new_text.is_empty() && file.old_text.as_deref() == Some("");
    let (old, new) = match line.chars().next() {
        Some('+') => (None, Some(&line[1..])),
        Some('-') => (Some(&line[1..]), None),
        Some(' ') => (Some(&line[1..]), Some(&line[1..])),
        Some('@') if is_first && line.trim() == "@@" => (None, None),
        Some('@') | None => (Some(line), Some(line)),
        Some(_) => (None, None),
    };
    if let (Some(text), Some(line)) = (&mut file.old_text, old) {
        text.push_str(line);
        text.push('\n');
    }
    if let Some(line) = new {
        file.new_text.push_str(line);
        file.new_text.push('\n');
    }
}

/// Paths the engine says the call created, or `None` when it does not say.
pub(super) fn created(output: Option<&Value>) -> Option<Vec<String>> {
    Some(
        list(output.filter(|output| output["files"].is_array())?, "files")
            .iter()
            .filter(|file| text(file, "action") == "created")
            .map(|file| text(file, "path").to_owned())
            .collect(),
    )
}

pub(super) struct Edits<'a> {
    pub tool: &'a str,
    pub chunks: &'a [Chunk],
    pub created: Option<Vec<String>>,
    pub root: &'a Path,
}

impl Edits<'_> {
    pub fn show(&self) -> (Vec<ToolContent>, Vec<Location>) {
        let mut content = Vec::new();
        let mut locations = Vec::new();
        for (file, chunks) in self.by_file() {
            // Chunks count lines in the old file; the user sees the new one.
            let mut shift = 0i64;
            for chunk in chunks {
                let path = self.root.join(file);
                match chunk.action.as_str() {
                    "rename" => {
                        let target = self.root.join(chunk.renamed_to.as_deref().unwrap_or(file));
                        locations.extend([at(&target, Some(1)), at(&path, None)]);
                        content.push(self.moved(chunk, path, target));
                    }
                    "remove" if chunk.removed.is_empty() => {
                        content.push(plain(format!("Deleted `{}`", relative(self.root, &path))));
                        locations.push(at(&path, None));
                    }
                    "remove" => {
                        locations.push(at(&path, None));
                        content.push(ToolContent::Diff(FileDiff {
                            path,
                            old_text: Some(chunk.removed.clone()),
                            new_text: String::new(),
                            hunks: None,
                        }));
                    }
                    _ => {
                        let line = i64::from(chunk.line) + shift;
                        shift += lines(&chunk.added) - lines(&chunk.removed);
                        locations.push(at(&path, u32::try_from(line.max(1)).ok()));
                        content.push(ToolContent::Diff(self.edited(chunk, path)));
                    }
                }
            }
        }
        (content, locations)
    }

    /// Files in the order they were changed, the chunks of each from top to bottom.
    fn by_file(&self) -> Vec<(&str, Vec<&Chunk>)> {
        let mut order = Vec::new();
        let mut files: BTreeMap<&str, Vec<&Chunk>> = BTreeMap::new();
        for chunk in self.chunks {
            files
                .entry(&chunk.file)
                .or_insert_with(|| {
                    order.push(chunk.file.as_str());
                    Vec::new()
                })
                .push(chunk);
        }
        order
            .into_iter()
            .map(|file| {
                let mut chunks = files.remove(file).unwrap_or_default();
                chunks.sort_by_key(|chunk| chunk.line);
                (file, chunks)
            })
            .collect()
    }

    fn edited(&self, chunk: &Chunk, path: PathBuf) -> FileDiff {
        let is_new = chunk.action == "add"
            || match &self.created {
                Some(created) => created.contains(&chunk.file),
                None => {
                    matches!(self.tool, "create_textdoc" | "apply_patch")
                        && chunk.fills_an_empty_file()
                }
            };
        let text = chunk.text();
        if is_new {
            // Tools show CRLF as LF, and only `create_textdoc` never writes it to a new file.
            let exact = chunk.action == "add" || self.tool == "create_textdoc";
            return FileDiff {
                hunks: exact.then(|| new_file_hunks(text)).flatten(),
                path,
                old_text: None,
                new_text: text.to_owned(),
            };
        }
        FileDiff {
            path,
            old_text: Some([&*chunk.before, &chunk.removed, &chunk.after].concat()),
            new_text: [&*chunk.before, text, &chunk.after].concat(),
            hunks: None,
        }
    }

    fn moved(&self, chunk: &Chunk, from: PathBuf, to: PathBuf) -> ToolContent {
        // `mv` moves the file as it is and reports its text as removed.
        if self.tool == "mv" || chunk.added == chunk.removed {
            let text = format!(
                "Moved `{}` to `{}`",
                relative(self.root, &from),
                relative(self.root, &to)
            );
            return ToolContent::Block(Block::Text(text));
        }
        ToolContent::Diff(FileDiff {
            path: to,
            old_text: Some(chunk.removed.clone()),
            new_text: chunk.added.clone(),
            hunks: None,
        })
    }
}

fn at(path: &Path, line: Option<u32>) -> Location {
    Location {
        path: path.to_owned(),
        line,
    }
}

fn lines(text: &str) -> i64 {
    i64::try_from(text.lines().count()).unwrap_or(i64::MAX)
}

/// The path as the user would write it: relative inside the project.
pub(super) fn relative(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(inside) if !inside.as_os_str().is_empty() => inside.display().to_string(),
        _ => path.display().to_string(),
    }
}

fn new_file_hunks(text: &str) -> Option<String> {
    if text.is_empty() || text.contains('\r') {
        return None;
    }
    let mut hunks = format!("@@ -0,0 +1,{} @@\n", lines(text));
    for line in text.split_inclusive('\n') {
        hunks.push('+');
        hunks.push_str(line);
    }
    if !text.ends_with('\n') {
        hunks.push_str("\n\\ No newline at end of file\n");
    }
    Some(hunks)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn show(
        tool: &str,
        output: Option<Value>,
        chunks: &[Value],
    ) -> (Vec<ToolContent>, Vec<Location>) {
        let chunks: Vec<_> = chunks.iter().filter_map(Chunk::read).collect();
        Edits {
            tool,
            chunks: &chunks,
            created: created(output.as_ref()),
            root: Path::new("/work"),
        }
        .show()
    }

    fn chunk(file: &str, action: &str, line: usize, removed: &str, added: &str) -> Value {
        json!({"file_name": file, "file_action": action, "line1": line, "line2": line,
            "lines_remove": removed, "lines_add": added, "file_name_rename": null,
            "application_details": ""})
    }

    fn diff(content: &ToolContent) -> &FileDiff {
        match content {
            ToolContent::Diff(diff) => diff,
            other => panic!("not a diff: {other:?}"),
        }
    }

    fn location(path: &str, line: Option<u32>) -> Location {
        at(Path::new(path), line)
    }

    #[test]
    fn hunks_of_one_file_are_located_in_the_new_file() {
        let mut first = chunk("/work/a.rs", "edit", 3, "old\n", "one\ntwo\nthree\n");
        first["lines_before"] = json!("above\n");
        first["lines_after"] = json!("below\n");
        let second = chunk("/work/a.rs", "edit", 10, "gone\n", "");
        let third = chunk("/work/a.rs", "edit", 20, "x\n", "y\n");
        let other = chunk("/work/b.rs", "edit", 7, "x\n", "y\n");
        // The engine does not promise an order.
        let (content, locations) = show("apply_patch", None, &[third, other, first, second]);
        assert_eq!(
            locations,
            [
                location("/work/a.rs", Some(3)),
                location("/work/a.rs", Some(12)),
                location("/work/a.rs", Some(21)),
                location("/work/b.rs", Some(7)),
            ]
        );
        assert_eq!(
            diff(&content[0]),
            &FileDiff {
                path: "/work/a.rs".into(),
                old_text: Some("above\nold\nbelow\n".into()),
                new_text: "above\none\ntwo\nthree\nbelow\n".into(),
                hunks: None,
            }
        );
    }

    #[test]
    fn a_patch_shows_what_it_would_do_to_each_file() {
        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@\n keep\n-old\n+new\n\n\
                     @@ fn b()\n-gone\n*** End of File\n*** Add File: b.rs\n+one\n+*** Delete File: x\n\
                     *** Update File: c.rs\n*** Move to: src/c.rs\n@@ fn c()\n-c\n+C\n\
                     *** Delete File: d.rs\n*** End Patch\n*** Delete File: ignored.rs";
        let shown = proposed(Path::new("/work"), patch);
        let texts = shown
            .iter()
            .filter(|part| !matches!(part, ToolContent::Diff(_)));
        let texts: Vec<_> = texts.collect();
        assert_eq!(
            texts,
            [&plain("Move `c.rs` to `src/c.rs`"), &plain("Delete `d.rs`")]
        );
        let files: Vec<_> = shown
            .iter()
            .filter_map(|part| match part {
                ToolContent::Diff(diff) => Some((
                    diff.path.to_str().unwrap(),
                    diff.old_text.as_deref(),
                    diff.new_text.as_str(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            files,
            [
                (
                    "/work/a.rs",
                    Some("keep\nold\n\n@@ fn b()\ngone\n"),
                    "keep\nnew\n\n@@ fn b()\n"
                ),
                ("/work/b.rs", None, "one\n*** Delete File: x\n"),
                ("/work/src/c.rs", Some("@@ fn c()\nc\n"), "@@ fn c()\nC\n"),
                // Its text is not in the patch.
                ("/work/d.rs", Some(""), ""),
            ]
        );
    }

    /// The engine reads these headers, too.
    #[test]
    fn no_step_of_a_patch_goes_unseen() {
        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@\n-a\n+b\n  *** Delete File:b.rs\n\
                     \t*** Add File:c.rs \n+c\n*** End Patch";
        let found: Vec<_> = steps(patch).collect();
        assert_eq!(
            found,
            [
                Step::Edit("a.rs"),
                Step::Delete("b.rs"),
                Step::Write("c.rs")
            ]
        );
        assert!(proposed(Path::new("/work"), patch).contains(&plain("Delete `b.rs`")));
        assert_eq!(proposed(Path::new("/work"), "not a patch"), []);
    }

    #[test]
    fn a_created_file_has_no_old_text_and_exact_hunks() {
        let created = json!({"files": [{"path": "/work/src/new.rs", "action": "created"}]});
        let chunk = chunk(
            "/work/src/new.rs",
            "edit",
            1,
            "",
            "fn a() {}\n\nfn b() {}\n\n",
        );
        let (content, _) = show("create_textdoc", Some(created), &[chunk]);
        let diff = diff(&content[0]);
        assert_eq!(diff.old_text, None);
        assert_eq!(
            diff.hunks.as_deref(),
            Some("@@ -0,0 +1,3 @@\n+fn a() {}\n+\n+fn b() {}\n")
        );
    }

    #[test]
    fn overwriting_an_empty_file_is_not_a_creation() {
        let modified = json!({"files": [{"path": "/work/a.rs", "action": "modified"}]});
        let chunk = chunk("/work/a.rs", "edit", 1, "", "x\n");
        let (content, _) = show("create_textdoc", Some(modified), &[chunk]);
        assert_eq!(diff(&content[0]).old_text.as_deref(), Some(""));
        assert_eq!(diff(&content[0]).hunks, None);
    }

    #[test]
    fn a_move_is_not_a_deletion() {
        let mut moved = chunk("/work/a.rs", "rename", 1, "text\n", "");
        moved["file_name_rename"] = json!("/work/b.rs");
        let (content, locations) = show("mv", None, std::slice::from_ref(&moved));
        assert_eq!(
            content,
            [ToolContent::Block(Block::Text(
                "Moved `a.rs` to `b.rs`".into()
            ))]
        );
        assert_eq!(
            locations,
            [
                location("/work/b.rs", Some(1)),
                location("/work/a.rs", None)
            ]
        );

        let replaced = chunk("/work/b.rs", "edit", 1, "lost\n", "text\n");
        let (content, _) = show("mv", None, &[moved, replaced]);
        assert_eq!(content.len(), 2);
        assert_eq!(diff(&content[1]).old_text.as_deref(), Some("lost\n"));
        assert_eq!(diff(&content[1]).new_text, "text\n");
    }

    #[test]
    fn a_patch_can_move_and_edit_at_once() {
        let mut moved = chunk("a.rs", "rename", 1, "old\n", "new\n");
        moved["file_name_rename"] = json!("sub/b.rs");
        let (content, _) = show("apply_patch", None, &[moved]);
        let diff = diff(&content[0]);
        assert_eq!(diff.path, Path::new("/work/sub/b.rs"));
        assert_eq!(diff.old_text.as_deref(), Some("old\n"));
        assert_eq!(diff.new_text, "new\n");
    }

    #[test]
    fn a_deletion_leaves_an_empty_text() {
        let (content, locations) = show(
            "rm",
            None,
            &[chunk("/work/a.rs", "remove", 1, "text\n", "")],
        );
        assert_eq!(diff(&content[0]).old_text.as_deref(), Some("text\n"));
        assert_eq!(diff(&content[0]).new_text, "");
        assert_eq!(locations, [location("/work/a.rs", None)]);
    }
}
