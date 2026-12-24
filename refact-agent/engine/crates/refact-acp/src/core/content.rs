//! A prompt in the engine's words.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde_json::{json, Value};
use url::Url;

use super::mentions;
use super::paths::Folder;
use crate::update::{Block, Link, ResourceBody};

/// The engine's limits for `context_files`. What does not fit goes into the text.
const MAX_FILES: usize = 5;
const MAX_FILE_CHARS: usize = 40_000;

/// Words that the engine runs wherever they stand in a message: the keys of `at_commands_dict`.
pub(super) const COMMANDS: &[&str] = &["@definition", "@file", "@knowledge-load", "@tree", "@web"];

/// The engine ends a word at white space, and drops these at its end.
pub(super) const WORD_ENDS: [char; 4] = ['!', '.', ',', '?'];

const BINARY: &[&str] = &[
    "7z", "avi", "bmp", "class", "dll", "dylib", "exe", "gif", "gz", "ico", "jar", "jpeg", "jpg",
    "mkv", "mov", "mp3", "mp4", "pdf", "png", "so", "tar", "wasm", "wav", "webm", "webp", "zip",
];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Message {
    pub content: Value,
    pub context_files: Vec<Value>,
}

impl Message {
    pub(crate) fn new(blocks: &[Block]) -> Self {
        Composer::default().compose(blocks)
    }

    /// Files and folders that the text mentions become what links to them become.
    pub(super) fn in_folder(folder: Folder, blocks: &[Block]) -> Self {
        let composer = Composer {
            folder: Some(folder),
            ..Composer::default()
        };
        composer.compose(blocks)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.context_files.is_empty()
            && match &self.content {
                Value::String(text) => text.trim().is_empty(),
                Value::Array(parts) => parts.is_empty(),
                _ => true,
            }
    }
}

/// The prompt as plain text, if that loses nothing.
pub(crate) fn plain_text(blocks: &[Block]) -> Option<String> {
    let message = Message::new(blocks);
    match message.content {
        Value::String(text) if message.context_files.is_empty() && !text.trim().is_empty() => {
            Some(text)
        }
        _ => None,
    }
}

/// A file, or lines of it, or a folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct FileRef {
    pub(super) path: PathBuf,
    pub(super) lines: Option<(u32, u32)>,
}

impl FileRef {
    fn parse(uri: &str) -> Option<Self> {
        let Ok(url) = Url::parse(uri) else {
            let path = PathBuf::from(uri);
            return path.is_absolute().then_some(Self {
                path,
                lines: None,
            });
        };
        if url.scheme() != "file" {
            return None;
        }
        Some(Self {
            path: url.to_file_path().ok()?,
            lines: url.fragment().and_then(line_range),
        })
    }
}

/// `L10`, `L10:20`, `L10-L20`, `10-20`, with or without columns (`L10C2-L20C5`).
pub(super) fn line_range(fragment: &str) -> Option<(u32, u32)> {
    let line = |part: &str| {
        let part = part.trim_start_matches(['L', 'l']);
        let digits = part.split(['C', 'c']).next()?;
        digits.parse::<u32>().ok().filter(|line| *line > 0)
    };
    match fragment.split_once(['-', ':']) {
        Some((first, last)) => {
            let (first, last) = (line(first)?, line(last)?);
            Some((first.min(last), first.max(last)))
        }
        None => line(fragment).map(|only| (only, only)),
    }
}

/// What the text ends with. A reference must not run into the next word.
#[derive(Clone, Copy, Default, PartialEq)]
enum End {
    #[default]
    Nothing,
    Text,
    Link,
    /// For the engine, which knows it by its words.
    Command,
}

#[derive(Default)]
struct Composer<'a> {
    /// Where to look for what the text mentions.
    folder: Option<Folder<'a>>,
    /// What the message has already, so that a mention of it needs nothing more.
    attached: HashSet<FileRef>,
    parts: Vec<Value>,
    text: String,
    end: End,
    files: Vec<Value>,
    file_chars: usize,
    overflow: String,
}

impl Composer<'_> {
    fn compose(mut self, blocks: &[Block]) -> Message {
        for block in blocks {
            self.add(block);
        }
        self.finish()
    }

    fn add(&mut self, block: &Block) {
        match block {
            Block::Text(text) => {
                if self.end == End::Text && !self.text.ends_with('\n') && !joins(text) {
                    self.text.push('\n');
                }
                self.typed(text);
            }
            Block::Image {
                mime_type,
                data,
            } => self.image(mime_type, data),
            Block::Link(link) => self.link(link),
            Block::Resource {
                uri,
                mime_type,
                body,
            } => self.resource(uri, mime_type.as_deref(), body),
        }
    }

    fn image(&mut self, mime_type: &str, data: &str) {
        self.end_text();
        let url = format!("data:{mime_type};base64,{data}");
        self.parts
            .push(json!({"type": "image_url", "image_url": {"url": url}}));
    }

    fn end_text(&mut self) {
        if !self.text.is_empty() {
            let text = std::mem::take(&mut self.text);
            self.parts.push(json!({"type": "text", "text": text}));
        }
        self.end = End::Nothing;
    }

    fn typed(&mut self, text: &str) {
        let folder = self.folder.as_ref();
        let mut at = 0;
        for mention in folder.map_or_else(Vec::new, |folder| mentions::find(text, folder)) {
            if self.has(&mention.file) {
                continue;
            }
            if let Some(command) = command(&mention.file, None) {
                self.plain(&text[at..mention.start]);
                self.reference(&command, End::Command);
                self.attached.insert(mention.file);
                at = mention.end;
            }
        }
        self.plain(&text[at..]);
    }

    fn has(&self, file: &FileRef) -> bool {
        let whole = FileRef {
            path: file.path.clone(),
            lines: None,
        };
        self.attached.contains(file) || self.attached.contains(&whole)
    }

    fn plain(&mut self, text: &str) {
        let apart = match self.end {
            End::Nothing | End::Text => false,
            End::Link => !joins(text),
            End::Command => !ends_word(text),
        };
        if apart && !text.is_empty() {
            self.text.push(' ');
        }
        self.text.push_str(text);
        self.end = End::Text;
    }

    fn reference(&mut self, reference: &str, end: End) {
        let joins = |c: char| c.is_whitespace() || (c == '(' && end == End::Link);
        if !self.text.is_empty() && !self.text.ends_with(joins) {
            self.text.push(' ');
        }
        self.text.push_str(reference);
        self.end = end;
    }

    fn link(&mut self, link: &Link) {
        let file = FileRef::parse(&link.uri);
        let mime_type = link.mime_type.as_deref();
        match file.as_ref().and_then(|file| command(file, mime_type)) {
            Some(command) => {
                self.reference(&command, End::Command);
                self.attached.extend(file);
            }
            None => self.reference(&markdown_link(&link.name, &link.uri), End::Link),
        }
    }

    fn resource(&mut self, uri: &str, mime_type: Option<&str>, body: &ResourceBody) {
        let text = match body {
            ResourceBody::Text(text) => Some(text.clone()),
            ResourceBody::Blob(data)
                if mime_type.is_some_and(|mime| mime.starts_with("image/")) =>
            {
                return self.image(mime_type.unwrap_or_default(), data);
            }
            ResourceBody::Blob(data) => base64::engine::general_purpose::STANDARD
                .decode(data)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .filter(|text| !text.contains('\0')),
        };
        self.reference(&markdown_link("", uri), End::Link);
        let Some(text) = text else {
            self.text
                .push_str(" (a binary file, which was not included)");
            return;
        };
        let chars = text.chars().count();
        let file = FileRef::parse(uri);
        self.attached.extend(file.clone());
        match file {
            Some(file)
                if self.files.len() < MAX_FILES && self.file_chars + chars <= MAX_FILE_CHARS =>
            {
                let (line1, line2) = lines_of(&text, file.lines);
                self.file_chars += chars;
                self.files.push(json!({
                    "file_name": file.path.to_string_lossy(),
                    "file_content": text,
                    "line1": line1,
                    "line2": line2,
                    "usefulness": 100.0,
                }));
            }
            _ => {
                let context = format!("\n\n<context ref=\"{uri}\">\n{text}\n</context>");
                self.overflow.push_str(&without_commands(&context));
            }
        }
    }

    fn finish(mut self) -> Message {
        let overflow = std::mem::take(&mut self.overflow);
        self.text.push_str(&overflow);
        let content = if self.parts.is_empty() {
            Value::String(self.text)
        } else {
            self.end_text();
            Value::Array(self.parts)
        };
        Message {
            content,
            context_files: self.files,
        }
    }
}

/// The engine expands `@file` and `@tree` into real context. For a file that does not exist it would
/// take one with a similar name.
fn command(file: &FileRef, mime_type: Option<&str>) -> Option<String> {
    let path = one_word(&file.path)?;
    if file.path.is_dir() {
        return Some(format!("@tree {path}"));
    }
    if !file.path.is_file() || is_binary(&file.path, mime_type) || !is_text(&file.path) {
        return None;
    }
    Some(match file.lines {
        Some((first, last)) => format!("@file {path}:{first}-{last}"),
        None => format!("@file {path}"),
    })
}

/// Whether the text continues a sentence without a space.
fn joins(text: &str) -> bool {
    text.starts_with(|c: char| c.is_whitespace() || ".,;:!?)]".contains(c))
}

/// Whether the engine sees that a word ended before this text.
fn ends_word(text: &str) -> bool {
    let rest = text.trim_start_matches(WORD_ENDS);
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

/// A path that the engine takes for one word: otherwise its address, in which white space is encoded.
fn one_word(path: &Path) -> Option<String> {
    let name = path.to_str()?;
    if !name.contains(char::is_whitespace) && !name.ends_with(WORD_ENDS) {
        return Some(name.to_owned());
    }
    let mut address = Url::from_file_path(path).ok()?.to_string();
    if address.ends_with(WORD_ENDS) {
        let last = address.pop()?;
        address.push_str(&format!("%{:02X}", u32::from(last)));
    }
    Some(address)
}

/// The lines that `text` covers. Clients name the selected range, but some send the whole file.
fn lines_of(text: &str, range: Option<(u32, u32)>) -> (u32, u32) {
    let count = u32::try_from(text.lines().count())
        .unwrap_or(u32::MAX)
        .max(1);
    match range {
        Some((first, last)) if count <= last - first + 2 => (first, first + count - 1),
        _ => (1, count),
    }
}

/// What a client embeds or names is no request of the user. A backslash leaves it readable and keeps
/// the engine from running it.
fn without_commands(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len());
    for piece in text.split_inclusive(char::is_whitespace) {
        // As the engine finds them.
        let word = piece.trim_end().trim_end_matches(WORD_ENDS);
        if COMMANDS.contains(&word) {
            quoted.push('\\');
        }
        quoted.push_str(piece);
    }
    quoted
}

/// By its beginning. The engine attaches nothing that is not UTF-8.
fn is_text(path: &Path) -> bool {
    let mut start = Vec::new();
    let read = File::open(path).and_then(|file| file.take(8192).read_to_end(&mut start));
    let is_utf8 = match std::str::from_utf8(&start) {
        Ok(_) => true,
        // Its last character was cut.
        Err(error) => error.error_len().is_none(),
    };
    read.is_ok() && is_utf8 && !start.contains(&0)
}

fn is_binary(path: &Path, mime_type: Option<&str>) -> bool {
    if let Some(mime_type) = mime_type {
        let kind = mime_type.split('/').next().unwrap_or_default();
        if matches!(kind, "image" | "audio" | "video") && mime_type != "image/svg+xml" {
            return true;
        }
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| BINARY.contains(&extension.to_ascii_lowercase().as_str()))
}

fn markdown_link(name: &str, uri: &str) -> String {
    let fallback = || {
        let path = uri.split(['#', '?']).next().unwrap_or(uri);
        path.trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(uri)
            .to_owned()
    };
    let name = if name.trim().is_empty() {
        fallback()
    } else {
        name.to_owned()
    };
    let name = name.replace(['[', ']', '\n'], " ");
    without_commands(&format!("[@{name}]({uri})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempFolder;

    fn text(text: &str) -> Block {
        Block::Text(text.into())
    }

    fn link(uri: &str) -> Block {
        Block::Link(Link {
            uri: uri.into(),
            name: "main.rs".into(),
            ..Link::default()
        })
    }

    fn resource(uri: &str, body: &str) -> Block {
        Block::Resource {
            uri: uri.into(),
            mime_type: None,
            body: ResourceBody::Text(body.into()),
        }
    }

    #[test]
    fn a_plain_prompt_is_passed_through_unchanged() {
        let message = Message::new(&[text("/review the last commit ")]);
        assert_eq!(message.content, json!("/review the last commit "));
        assert!(message.context_files.is_empty());
        assert!(Message::new(&[]).is_empty());
        assert!(Message::new(&[text(" \n")]).is_empty());
    }

    /// A folder with these files, and its URI.
    fn folder_with(files: &[&str]) -> (TempFolder, String) {
        let folder = TempFolder::new();
        for file in files {
            let file = folder.0.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        let uri = Url::from_file_path(&folder.0).unwrap().to_string();
        (folder, uri)
    }

    #[test]
    fn links_become_mentions_that_the_engine_expands() {
        let (folder, uri) = folder_with(&["main.rs", "lib.rs"]);
        let message = Message::new(&[
            text("Compare "),
            link(&format!("{uri}/main.rs#L5:10")),
            text("with"),
            link(&format!("{uri}/lib.rs#L7")),
            text(", and see"),
            link(&format!("{uri}/")),
            link("https://example.com/a"),
        ]);
        let path = folder.0.display();
        assert_eq!(
            message.content,
            format!("Compare @file {path}/main.rs:5-10 with @file {path}/lib.rs:7-7, and see @tree {path}/ [@main.rs](https://example.com/a)")
        );
    }

    #[test]
    fn a_path_that_is_not_one_word_is_given_as_its_address() {
        let (_folder, uri) = folder_with(&["my notes.md", "really?", "a b/c.md"]);
        let links = ["my%20notes.md#L2-L3", "really%3F", "a%20b"];
        let links = links.map(|name| link(&format!("{uri}/{name}")));
        let expected =
            format!("@file {uri}/my%20notes.md:2-3 @file {uri}/really%3F @tree {uri}/a%20b");
        assert_eq!(Message::new(&links).content, expected);
    }

    #[test]
    fn what_the_engine_cannot_read_stays_a_link() {
        let (_folder, uri) = folder_with(&["logo.png"]);
        let links = ["logo.png", "gone.rs", "gone/"].map(|name| format!("{uri}/{name}"));
        let message = Message::new(&links.each_ref().map(|uri| link(uri)));
        let shown = links.map(|uri| format!("[@main.rs]({uri})"));
        assert_eq!(message.content, shown.join(" "));
    }

    /// `parse_words_from_line` in the engine splits at white space and drops `!`, `.`, `,` and `?` at
    /// the end of a word.
    #[test]
    fn only_what_the_user_typed_runs_commands() {
        let typed = "@file a.rs and @web https://a.example";
        let embedded = "/** @file main.cpp */\n@tree, @web!? @definition\u{a0}@knowledge-load.\n";
        let message = Message::new(&[text(typed), resource("zed:///notes", embedded)]);
        let content = message.content.as_str().unwrap();
        let quoted =
            "/** \\@file main.cpp */\n\\@tree, \\@web!? \\@definition\u{a0}\\@knowledge-load.\n";
        assert!(content.starts_with(typed), "{content}");
        assert!(content.contains(quoted), "{content}");

        let harmless = "@files (@file) @file: @FILE me@web a@file \\@tree @file;";
        assert_eq!(without_commands(harmless), harmless);
        let named = Block::Link(Link {
            uri: "docs://1".into(),
            name: "notes @web x".into(),
            ..Link::default()
        });
        let message = Message::new(&[named]);
        assert_eq!(message.content, "[@notes \\@web x](docs://1)");
    }

    #[test]
    fn embedded_files_keep_their_unsaved_text_and_lines() {
        let message = Message::new(&[
            text("Fix"),
            resource("file:///work/a.rs#L5:6", "let a = 1;\nlet b = 2;"),
            text("please"),
            resource("file:///work/b.rs", "one\ntwo\nthree\n"),
        ]);
        assert_eq!(
            message.content,
            json!("Fix [@a.rs](file:///work/a.rs#L5:6) please [@b.rs](file:///work/b.rs)")
        );
        assert_eq!(
            message.context_files,
            vec![
                json!({"file_name": "/work/a.rs", "file_content": "let a = 1;\nlet b = 2;",
                       "line1": 5, "line2": 6, "usefulness": 100.0}),
                json!({"file_name": "/work/b.rs", "file_content": "one\ntwo\nthree\n",
                       "line1": 1, "line2": 3, "usefulness": 100.0}),
            ]
        );
    }

    #[test]
    fn a_whole_file_with_a_range_is_numbered_from_its_first_line() {
        let message = Message::new(&[resource("file:///work/a.rs#L2:3", "1\n2\n3\n4\n5\n6")]);
        assert_eq!(message.context_files[0]["line1"], 1);
        assert_eq!(message.context_files[0]["line2"], 6);
    }

    #[test]
    fn what_exceeds_the_engine_limits_goes_into_the_text() {
        let blocks: Vec<Block> = (0..6)
            .map(|n| resource(&format!("file:///work/{n}.rs"), &format!("body {n}")))
            .chain([resource("zed:///agent/untitled-buffer", "draft")])
            .collect();
        let message = Message::new(&blocks);
        assert_eq!(message.context_files.len(), MAX_FILES);
        let content = message.content.as_str().unwrap();
        assert!(content.contains("<context ref=\"file:///work/5.rs\">\nbody 5\n</context>"));
        assert!(content.contains("<context ref=\"zed:///agent/untitled-buffer\">\ndraft\n"));
        assert!(!content.contains("body 4"));

        let big = "x".repeat(MAX_FILE_CHARS + 1);
        let message = Message::new(&[resource("file:///work/big.rs", &big)]);
        assert!(message.context_files.is_empty());
        assert!(message.content.as_str().unwrap().contains(&big));
    }

    #[test]
    fn images_keep_their_place_between_texts() {
        let image = Block::Image {
            mime_type: "image/png".into(),
            data: "AAAA".into(),
        };
        let message = Message::new(&[text("before"), image, text("after")]);
        assert_eq!(
            message.content,
            json!([
                {"type": "text", "text": "before"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                {"type": "text", "text": "after"},
            ])
        );
        assert_eq!(plain_text(&[text("a"), text("b")]).as_deref(), Some("a\nb"));
        assert_eq!(plain_text(&[resource("file:///a", "b")]), None);
    }

    #[test]
    fn blobs_are_decoded_when_they_are_text_and_named_when_they_are_not() {
        let blob = |uri: &str, data: &str| Block::Resource {
            uri: uri.into(),
            mime_type: Some("application/octet-stream".into()),
            body: ResourceBody::Blob(data.into()),
        };
        let message = Message::new(&[blob("file:///a.txt", "aGk="), blob("file:///b.bin", "AAE=")]);
        assert_eq!(message.context_files.len(), 1);
        assert_eq!(message.context_files[0]["file_content"], "hi");
        assert_eq!(
            message.content,
            json!("[@a.txt](file:///a.txt) [@b.bin](file:///b.bin) (a binary file, which was not included)")
        );
    }

    #[test]
    fn line_fragments() {
        for (fragment, lines) in [
            ("L10", Some((10, 10))),
            ("L10:20", Some((10, 20))),
            ("L20-L10", Some((10, 20))),
            ("10-20", Some((10, 20))),
            ("L10C4-L12C1", Some((10, 12))),
            ("L0", None),
            ("heading", None),
        ] {
            assert_eq!(line_range(fragment), lines, "{fragment}");
        }
    }
}
