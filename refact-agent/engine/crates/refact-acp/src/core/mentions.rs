//! Files and folders that the user mentions in the text of a prompt, as `@path` or `` @`path` ``.
//!
//! The notation of Claude Code, which JetBrains Air sends to every agent. A name counts only if it
//! exists in the project, and code is left alone.

use super::content::{line_range, FileRef, COMMANDS, WORD_ENDS};
use super::paths::Folder;

/// No path is longer, but pasted text without white space can be.
const LONGEST: usize = 4096;

pub(super) struct Mention {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) file: FileRef,
}

pub(super) fn find(text: &str, folder: &Folder) -> Vec<Mention> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(next) = text[at..].find(['@', '`', '~']) {
        at += next;
        let (before, rest) = text.split_at(at);
        let line = before.trim_end_matches([' ', '\t']);
        let starts_line = line.is_empty() || line.ends_with('\n');
        let starts_word = starts_line || before.ends_with(|c: char| c.is_whitespace() || c == '(');
        let is_target = before.ends_with("](");
        at += if let Some(code) = starts_line.then(|| fenced_code(rest)).flatten() {
            code
        } else if rest.starts_with('`') {
            inline_code(rest)
        } else if let Some((length, file)) = (starts_word && !is_target)
            .then(|| mention(rest, folder))
            .flatten()
        {
            found.push(Mention {
                start: at,
                end: at + length,
                file,
            });
            length
        } else {
            1
        };
    }
    found
}

/// The length of the mention that the text begins with, and what it names.
fn mention(text: &str, folder: &Folder) -> Option<(usize, FileRef)> {
    let after = text.strip_prefix('@')?;
    if let Some(quoted) = after.strip_prefix('`') {
        let name = &quoted[..quoted.find(['`', '\n'])?];
        return Some((name.len() + 3, locate(name, folder)?));
    }
    let mut name = after.split(char::is_whitespace).next()?;
    let is_command = COMMANDS.contains(&text[..=name.len()].trim_end_matches(WORD_ENDS));
    if is_command || name.len() > LONGEST {
        return None;
    }
    loop {
        if let Some(file) = locate(name, folder) {
            return Some((name.len() + 1, file));
        }
        name = name.strip_suffix(ends_sentence)?;
    }
}

/// What can follow a name without a space.
fn ends_sentence(c: char) -> bool {
    ".,;:!?)]}>\"'".contains(c) || !(c.is_ascii() || c.is_alphanumeric())
}

/// Also with lines: `a.py:3-9`, `a.py#L3-9`.
fn locate(name: &str, folder: &Folder) -> Option<FileRef> {
    let whole = folder.find(name).map(|path| FileRef {
        path,
        lines: None,
    });
    whole.or_else(|| {
        ['#', ':'].into_iter().find_map(|mark| {
            let (name, lines) = name.rsplit_once(mark)?;
            let lines = Some(line_range(lines)?);
            let path = folder.find(name).filter(|path| path.is_file())?;
            Some(FileRef {
                path,
                lines,
            })
        })
    })
}

/// The length of the fenced code that the text begins with. Without its end that is everything.
fn fenced_code(text: &str) -> Option<usize> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    let (fence, info) = fence(first)?;
    if info.contains('`') {
        return None;
    }
    let mut length = first.len();
    for line in lines {
        length += line.len();
        if self::fence(line)
            .is_some_and(|(end, rest)| end.starts_with(fence) && rest.trim().is_empty())
        {
            break;
        }
    }
    Some(length)
}

/// The marks of a line that begins or ends fenced code, and what follows them.
fn fence(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let marks = line.len() - line.trim_start_matches(mark).len();
    (marks >= 3).then(|| line.split_at(marks))
}

/// The length of the inline code that the text begins with, or of its backticks if none end it.
fn inline_code(text: &str) -> usize {
    let backticks = |at: usize| text.len() - at - text[at..].trim_start_matches('`').len();
    let marks = backticks(0);
    let mut at = marks;
    while let Some(next) = text[at..].find(['`', '\n']) {
        at += next;
        if text[at..].starts_with("\n\n") {
            break;
        }
        let found = backticks(at);
        at += found.max(1);
        if found == marks {
            return at;
        }
    }
    marks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Workspace, Worktree};
    use crate::core::content::Message;
    use crate::testing::{workspace, TempFolder, PROJECT};
    use crate::update::Block;

    /// A session in a project with a few files, next to another project.
    fn session() -> (TempFolder, Workspace) {
        let folder = TempFolder::new();
        for file in [
            "project/main.py",
            "project/src/util.py",
            "project/test/adds.bats",
            "project/my docs/read me.md",
            "project/notes.",
            "project/logo.png",
            "project/web",
            "project/example.com",
            "project-2/.env",
        ] {
            let file = folder.0.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
        std::fs::write(folder.0.join("project/data"), "SQLite\0").unwrap();
        let workspace = workspace(PROJECT, folder.0.join("project"));
        (folder, workspace)
    }

    /// What Refact gets for these texts. `ROOT` stands for the project.
    fn sent(workspace: &Workspace, texts: &[&str]) -> String {
        let place = Folder {
            workspace,
            paths: None,
        };
        let text = |text: &&str| Block::Text((*text).into());
        let blocks: Vec<_> = texts.iter().map(text).collect();
        let message = Message::in_folder(place, &blocks);
        let content = message.content.as_str().unwrap();
        let root = format!("{}/", workspace.project.root.display());
        content.replace(&root, "ROOT/")
    }

    #[test]
    fn a_mention_ends_where_its_name_does() {
        let (_folder, workspace) = session();
        for (typed, expected) in [
            ("@main.py", "@file ROOT/main.py"),
            (
                "See @main.py, @src/: (@src/util.py)!",
                "See @file ROOT/main.py, @tree ROOT/src : ( @file ROOT/src/util.py )!",
            ),
            (
                "Is it @main.py?!\n@src/",
                "Is it @file ROOT/main.py?!\n@tree ROOT/src",
            ),
            ("@src/../main.py", "@file ROOT/main.py"),
            (
                "@./src [see @`my docs/`]",
                "@tree ROOT/src [see @tree file://ROOT/my%20docs ]",
            ),
            ("看 @main.py。", "看 @file ROOT/main.py 。"),
            // Files that are really called that.
            ("@notes.", "@file file://ROOT/notes%2E"),
            ("@./web", "@file ROOT/web"),
            (
                "@`my docs/read me.md`s",
                "@file file://ROOT/my%20docs/read%20me.md s",
            ),
            // Lines.
            (
                "@main.py:9-3, @main.py#L7.",
                "@file ROOT/main.py:3-9, @file ROOT/main.py:7-7.",
            ),
            (
                "@`my docs/read me.md#L2:3`",
                "@file file://ROOT/my%20docs/read%20me.md:2-3",
            ),
            // Code that has ended, or never began.
            (
                "```\ncode\n``` \n@main.py",
                "```\ncode\n``` \n@file ROOT/main.py",
            ),
            ("`a` ``b` @main.py", "`a` ``b` @file ROOT/main.py"),
            ("`a\n\n@main.py `", "`a\n\n@file ROOT/main.py `"),
        ] {
            assert_eq!(sent(&workspace, &[typed]), expected);
        }
        let absolute = format!("@{}", workspace.cwd.join("main.py").display());
        assert_eq!(sent(&workspace, &[&absolute]), "@file ROOT/main.py");
    }

    #[test]
    fn everything_else_stays_as_it_was_typed() {
        let (_folder, workspace) = session();
        for typed in [
            "@symbol:twice @commit:644784cd @param @types/node @gone.py @`gone.py` @`",
            "me@example.com x@main.py \\@main.py \"@main.py\" '@main.py' «@main.py» @@main.py",
            "[@main.py](x) [main](@main.py) [@main.py] {@main.py} <b>@main.py</b>",
            "@ @. @.. @/ @./ @`` @`/` @` main.py`",
            "@main.pyc @main.py/x @src/gone.py @main.py-old @main.py,x",
            // Words that folders are called, too.
            "@test \"adds\" {\n  @src. @src:\r\n}\t@`src` ",
            // Not text, whatever the name says.
            "@logo.png @data and @data:1-2",
            "@main.py:0 @main.py:x @main.py#top @src/:1-2",
            "@web @file main.py, @tree src and @definition main",
            "```py\n@main.py\n```",
            "- list\n    ~~~~\n    @main.py\n    ~~~\n\n    @main.py",
            "````\n```\n@main.py\n````",
            "Run `cat @main.py` or ``a ` @main.py`` or `a\n@main.py`",
        ] {
            assert_eq!(sent(&workspace, &[typed]), typed);
        }
    }

    #[test]
    fn a_file_or_folder_is_attached_once() {
        let (_folder, workspace) = session();
        for (typed, expected) in [
            (
                "@main.py, @main.py and @./main.py:3-9",
                "@file ROOT/main.py, @main.py and @./main.py:3-9",
            ),
            ("@src/ (@src/) @./src", "@tree ROOT/src (@src/) @./src"),
            (
                "@main.py:3-9 @main.py#L3-L9 @main.py",
                "@file ROOT/main.py:3-9 @main.py#L3-L9 @file ROOT/main.py",
            ),
        ] {
            assert_eq!(sent(&workspace, &[typed]), expected);
        }
        assert_eq!(
            sent(&workspace, &["@src/", "@main.py\n", "@src/ @main.py"]),
            "@tree ROOT/src\n@file ROOT/main.py\n@src/ @main.py"
        );
    }

    /// Where the disk ignores case, it finds these all the same.
    #[test]
    fn a_name_in_another_case_is_no_mention() {
        let (_folder, workspace) = session();
        let typed = "@Main.py @SRC/util.py @src/Util.py @Test/ @`My docs/read me.md`";
        assert_eq!(sent(&workspace, &[typed]), typed);
    }

    #[test]
    fn a_name_outside_of_the_project_is_no_mention() {
        let (folder, mut workspace) = session();
        let neighbour = folder.0.join("project-2").display().to_string();
        let typed = format!(
            "@/etc/hosts @/etc/ @../project-2/.env @../project-2/ @{neighbour}/.env @../ @../../"
        );
        assert_eq!(sent(&workspace, &[&typed]), typed);

        workspace.cwd = workspace.project.root.join("src");
        assert_eq!(
            sent(&workspace, &["@util.py @../main.py @../../project-2/.env"]),
            "@file ROOT/src/util.py @file ROOT/main.py @../../project-2/.env"
        );

        let tree = folder.0.join("tree");
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join("main.py"), "").unwrap();
        workspace.cwd = tree.join("src");
        workspace.worktree = Some(Worktree {
            id: "tree".into(),
            root: tree.clone(),
        });
        let main = workspace.project.root.join("main.py");
        let typed = format!("@../main.py @{} @../../project-2/.env", main.display());
        assert_eq!(
            sent(&workspace, &[&typed]),
            format!(
                "@file {}/main.py @file ROOT/main.py @../../project-2/.env",
                tree.display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_leads_out_of_the_project_is_no_mention() {
        let (_folder, workspace) = session();
        for (link, target) in [
            ("env", "../project-2/.env"),
            ("neighbour", "../project-2"),
            ("same.py", "main.py"),
            ("same", "src"),
            ("gone", "../gone"),
        ] {
            std::os::unix::fs::symlink(target, workspace.cwd.join(link)).unwrap();
        }
        let typed = "@env @neighbour/ @neighbour/.env @gone";
        assert_eq!(sent(&workspace, &[typed]), typed);
        assert_eq!(
            sent(&workspace, &["@same.py @same/util.py"]),
            "@file ROOT/same.py @file ROOT/same/util.py"
        );
    }
}
