//! What a command that only looks shows to the model.

use std::path::{Component, Path, PathBuf};

use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::files_in_workspace::filter_privacy_allowed_files_for_model_context;
use crate::privacy::filename_filter::check_path;

/// Whether it is clear which files the command shows, and the model's provider may see them all.
/// `cwd` is the folder in which the editor started the chat.
pub(super) async fn shows_only_allowed_files(
    ccx: &AMutex<AtCommandsContext>,
    cwd: &Path,
    command: &str,
) -> bool {
    let Some(files) = named_files(cwd, command) else {
        return false;
    };
    let (gcx, model) = {
        let ccx = ccx.lock().await;
        (ccx.app.gcx.clone(), ccx.current_model.clone())
    };
    for file in &files {
        // If there is no such file, the IDE understands the name in another way.
        let file_found = tokio::fs::metadata(file).await;
        if !file_found.is_ok_and(|found| found.is_file()) || check_path(&gcx, &model, file).is_err()
        {
            return false;
        }
    }
    filter_privacy_allowed_files_for_model_context(gcx, files.clone()).await == files
}

/// The files that the command names, or `None` if that is not clear. Versions of the IDE read a
/// command differently. Clear is only what all of them read like this or refuse.
fn named_files(cwd: &Path, command: &str) -> Option<Vec<PathBuf>> {
    let mut words = words(command)?.into_iter();
    let takes_list = words.next()? == "lint_files";
    let mut files = Vec::new();
    while let Some(word) = words.next() {
        let option = word.strip_prefix("--")?;
        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, value.to_owned()),
            None => (option, words.next()?),
        };
        // Some versions trim a value before they look at it, and some look for options such as
        // `--format` before they know which words are values.
        if value.trim() != value || value.starts_with('-') {
            return None;
        }
        match name.to_lowercase().replace(['_', '-'], "").as_str() {
            "files" if takes_list && value.starts_with('[') => {
                files.extend(serde_json::from_str::<Vec<String>>(&value).ok()?);
            }
            "files" if takes_list => files.push(value),
            "filepath" if !takes_list => files.push(value),
            // The IDE may ignore it and look in the project of the chat.
            "projectpath" if Path::new(&value) == cwd => {}
            "minseverity" | "timeout" | "cellid" => {}
            _ => return None,
        }
    }
    let is_clear = !files.is_empty() && files.iter().all(|file| is_plain(file));
    is_clear.then(|| files.iter().map(|file| cwd.join(file)).collect())
}

/// Whether the IDE looks for the file under this very name. It trims names, even in a list, and
/// takes control characters for white space. Its file tools know URLs, places in an archive and
/// backslashes on every system. `..` it removes from the text, without following links.
fn is_plain(name: &str) -> bool {
    name.trim() == name
        && !name.contains(char::is_control)
        && !["://", "!/"].iter().any(|special| name.contains(special))
        && (cfg!(windows) || !name.contains('\\'))
        && !Path::new(name)
            .components()
            .any(|part| part == Component::ParentDir)
}

/// Splits the command at spaces outside quotes. `None` if a quote stays open, or if the versions
/// of the IDE differ about a backslash.
fn words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' ' && quote.is_none() {
            words.extend(word.take());
            continue;
        }
        let word = word.get_or_insert_with(String::new);
        let next = chars.peek().copied();
        match (quote, c) {
            (Some('"'), '\\') if next == Some('"') => word.extend(chars.next()),
            (Some('\''), '\\') if next == Some('\'') => return None,
            (None, '\\') if matches!(next, Some(' ' | '\'' | '"')) => return None,
            (None, '\'' | '"') => quote = Some(c),
            (Some(open), _) if open == c => quote = None,
            _ => word.push(c),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_names_its_files_in_every_way_the_ide_knows() {
        let cwd = std::env::temp_dir().join("my project");
        let named = |command: &str| named_files(&cwd, command);
        let in_cwd = |files: &[&str]| Some(files.iter().map(|file| cwd.join(file)).collect());

        let list = r#"lint_files --files '["src/a b.py","app/[id].tsx"]'"#;
        for command in [
            list.to_owned(),
            format!("{list} --min_severity strong_warning --timeout 5000"),
            r#"lint_files --files='["src/a b.py", "app/[id].tsx"]'"#.into(),
            r#"lint_files --files "[\"src/a b.py\",\"app/[id].tsx\"]""#.into(),
            "lint_files --files 'src/a b.py' --files app/[id].tsx".into(),
            "lint_files  --Files src/'a b'.py --min-severity=error --files=\"app/[id].tsx\" "
                .into(),
        ] {
            let expected = in_cwd(&["src/a b.py", "app/[id].tsx"]);
            assert_eq!(named(&command), expected, "{command}");
        }
        for command in [
            "get_notebook_state --file_path a.ipynb",
            "wait_cell_execution --filePath=a.ipynb --cell_id 1",
            "get_python_environment --file-path a.ipynb",
        ] {
            assert_eq!(named(command), in_cwd(&["a.ipynb"]), "{command}");
        }
        for command in [
            format!("lint_files --files '{}'", cwd.join("a.py").display()),
            format!("lint_files --files a.py --projectPath '{}'", cwd.display()),
        ] {
            assert_eq!(named(&command), in_cwd(&["a.py"]), "{command}");
        }
    }

    #[test]
    fn files_are_unknown_if_the_ide_could_read_the_command_in_another_way() {
        let commands = [
            "",
            "lint_files",
            "lint_files --files",
            "lint_files --files []",
            "lint_files --files [a.py,b.py]",
            r#"lint_files --files '["a.py",1]'"#,
            "lint_files --files a.py b.py",
            "lint_files --files a.py -f b.py",
            "lint_files --files a.py -- b.py",
            "lint_files --files --timeout b.py",
            "lint_files --files a.py --directory src",
            "lint_files --file_path a.py",
            "lint_files --files a.py --projectPath here",
            "lint_files --files a.py --projectPath /project/src",
            "lint_files --files a.py --projectPath /project --projectPath /other",
            "lint_files --files ../a.py",
            r#"lint_files --files '["a.py","src/../b.py"]'"#,
            // The IDE takes the first as a list and removes the space from the others.
            "lint_files --files ' [secret.py]'",
            "lint_files --files 'a.py '",
            r#"lint_files --files '["a.py"," b.py"]'"#,
            r#"lint_files --files '["a.py\u00a0"]'"#,
            r#"lint_files --files '["\u001fa.py"]'"#,
            "lint_files --files a.py --timeout ' 5'",
            // Newer versions take `--format` away before they pair options with values.
            "get_notebook_state --cell_id --format=json --file_path a.ipynb",
            "lint_files --files=-a.py",
            "lint_files --files 'a.py",
            r"lint_files --files a\ b.py",
            r"lint_files --files 'a\' b.py'",
            r#"lint_files --files a\"b.py"#,
            "get_notebook_state",
            "get_notebook_state --file_path file:///a.ipynb",
            "get_notebook_state --file_path a.jar!/a.ipynb",
            #[cfg(not(windows))]
            r"get_notebook_state --file_path a\b.ipynb",
            "get_notebook_state --files a.ipynb",
            "wait_cell_execution --cell_id 1",
        ];
        let is_clear = |command: &&str| named_files(Path::new("/project"), command).is_some();
        let clear: Vec<_> = commands.into_iter().filter(is_clear).collect();
        assert!(clear.is_empty(), "{clear:#?}");
    }
}
