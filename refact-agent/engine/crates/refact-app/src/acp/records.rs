//! Keeps the records of Refact's chats out of Git's sight.
//!
//! JetBrains Air takes a checkpoint of all files that Git does not ignore, shows what changed during a
//! turn and offers to undo it. Refact keeps its chats in the project, so that would undo the chat.

use std::io::{self, ErrorKind};
use std::path::Path;
use std::time::Duration;

use refact_acp::records::{belongs, RECORDS};
use refact_lsp::git::cli::{git_args, run_git_cli, GitCliOptions, GitCliOutput};
use tokio::fs;
use tokio::io::AsyncWriteExt;

/// Tells our file from one of the user's. Whoever changes the wording must still recognize this one.
const HEADING: &str = "# Written by Refact, so that Undo in JetBrains Air spares your chats. \
                       Delete this line, and Refact leaves the file alone.";

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Room for the names of several 100,000 files, should someone commit all their chats.
const GIT_OUTPUT: usize = 64 << 20;

/// Lists the records in a `.gitignore` inside `.refact`. So other projects and other working trees of
/// the repository do not notice, and it goes away with the folder.
pub async fn hide_from_git(project: &Path) -> io::Result<()> {
    if !project
        .ancestors()
        .any(|folder| folder.join(".git").exists())
    {
        return Ok(());
    }
    let folder = project.join(".refact");
    match fs::symlink_metadata(&folder).await {
        Ok(found) if found.is_dir() => {}
        // Git does not look behind a link, and a file holds no records.
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => fs::create_dir_all(&folder).await?,
        Err(error) => return Err(error),
    }
    let file = folder.join(".gitignore");
    let present = match fs::symlink_metadata(&file).await {
        Ok(found) if found.is_file() => {
            let text = String::from_utf8_lossy(&fs::read(&file).await?).into_owned();
            if text.lines().next() != Some(HEADING) {
                return Ok(());
            }
            text
        }
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let committed = match committed_in(&folder).await {
        Ok(Some(names)) => names,
        Ok(None) => return Ok(()),
        // A lost chat is worse than a hidden file.
        Err(error) => {
            let folder = folder.display();
            tracing::warn!(%folder, %error, "Git does not tell what is committed, so all records are hidden");
            String::new()
        }
    };
    let mut text = format!("{HEADING}\n/.gitignore\n");
    for record in RECORDS {
        // Git quotes unusual names.
        let mut committed = committed.lines().map(|name| name.trim_matches('"'));
        if !committed.any(|name| belongs(name, record)) {
            text += record;
            text.push('\n');
        }
    }
    if text == present {
        return Ok(());
    }
    replace(&file, &text).await
}

/// The names of the files in `folder` that the user has committed, or `None` if the user ignores all
/// that is in it.
async fn committed_in(folder: &Path) -> Result<Option<String>, String> {
    // Our own file has no pattern for this name.
    let any_record = ["check-ignore", "--quiet", "records/chat.json"];
    if ask_git(folder, &any_record).await?.success {
        return Ok(None);
    }
    Ok(Some(ask_git(folder, &["ls-files"]).await?.stdout))
}

async fn ask_git(folder: &Path, question: &[&str]) -> Result<GitCliOutput, String> {
    let options = GitCliOptions {
        timeout: GIT_TIMEOUT,
        max_output_bytes: GIT_OUTPUT,
        ..GitCliOptions::default()
    };
    let answer = run_git_cli(folder, &git_args(question), options)
        .await
        .map_err(|error| error.to_string())?;
    match answer.exit_code {
        // 1 means no.
        Some(0 | 1) => Ok(answer),
        _ => Err(answer.combined_tail(300)),
    }
}

/// In one step, so that agents that start at once cannot leave half a file.
async fn replace(file: &Path, text: &str) -> io::Result<()> {
    let new = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let written = async {
        let mut new_file = fs::File::create(&new).await?;
        new_file.write_all(text.as_bytes()).await?;
        new_file.sync_all().await?;
        drop(new_file);
        fs::rename(&new, file).await
    }
    .await;
    if written.is_err() {
        let _ = fs::remove_file(&new).await;
    }
    written
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    use super::hide_from_git;

    /// A repository with a project in its root and another one in `packages/app`.
    struct Checkout(tempfile::TempDir);

    impl Checkout {
        fn new() -> Self {
            let checkout = Self(tempfile::tempdir().unwrap());
            checkout.git(&["init", "--quiet"]);
            // Whatever this computer ignores everywhere.
            checkout.git(&["config", "core.excludesFile", ""]);
            checkout
        }

        fn root(&self) -> PathBuf {
            dunce::canonicalize(self.0.path()).unwrap()
        }

        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .args(args)
                .current_dir(self.0.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.root().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.root().join(path)).ok()
        }

        /// What a checkpoint would take along, besides the files that are committed.
        fn seen_by_git(&self) -> Vec<String> {
            let all = self.git(&["ls-files", "--others", "--exclude-standard"]);
            all.lines().map(str::to_owned).collect()
        }
    }

    const IGNORED: &str = ".refact/.gitignore";

    #[tokio::test]
    async fn editors_do_not_see_the_chats_as_changes_of_the_agent() {
        let checkout = Checkout::new();
        for record in [
            ".automations.catalog.lock",
            "access.json",
            "apps/.store.lock",
            "apps/board/.local/datasets/standalone/rows.json",
            "apps/board/.local/state/shared.json",
            "automations.json",
            "background_agents/records.json",
            "buddy/state.json",
            "candidate-artifacts/a1/meta.json",
            "chat-aliases.lock",
            "chat-archive.json",
            "chat-mail.json",
            "collaboration/collaboration.sqlite-wal",
            "coordination/work.sqlite",
            "memo-extraction-index.json",
            "memo-extraction-locks/c1.lock",
            "operator-recovery/r1.json",
            "organization.sqlite-shm",
            "project_information.yaml",
            "reviews/reviews.sqlite",
            "scheduled_tasks.migrated.json",
            "shell_audit.jsonl",
            "stats/00000001.jsonl",
            "tasks/t1/board.yaml",
            "trajectories/c1/c1.json",
            "trajectory_archive/c1.json",
            "workspaces.json.lock",
        ] {
            checkout.write(&format!(".refact/{record}"), "");
        }
        // What people and agents write on purpose, and names that only look like records.
        let visible = [
            ".refact/apps/board/.local/active.json",
            ".refact/apps/board/app.json",
            ".refact/chat-notes.md",
            ".refact/commands/ship.md",
            ".refact/integrations.d/github.yaml",
            ".refact/knowledge/tasks/note.md",
            ".refact/privacy.yaml",
            ".refact/skills/stats/SKILL.md",
            "main.py",
            "packages/app/.refact/trajectories/c2/c2.json",
            "tasks/mine.md",
        ];
        for path in visible {
            checkout.write(path, "");
        }

        hide_from_git(&checkout.root()).await.unwrap();
        assert_eq!(checkout.seen_by_git(), visible);
        hide_from_git(&checkout.root().join("packages/app"))
            .await
            .unwrap();
        let of_the_other_project = "packages/app/.refact/trajectories/c2/c2.json";
        assert!(!checkout
            .seen_by_git()
            .contains(&of_the_other_project.to_owned()));
    }

    #[tokio::test]
    async fn a_project_that_ignores_them_is_left_alone() {
        for rule in [".refact/", ".refact/*\n!.refact/tasks/"] {
            let checkout = Checkout::new();
            checkout.write(".gitignore", rule);
            hide_from_git(&checkout.root()).await.unwrap();
            assert_eq!(checkout.read(IGNORED), None, "{rule}");
        }
    }

    #[tokio::test]
    async fn records_that_the_user_commits_stay_visible() {
        let checkout = Checkout::new();
        let project = checkout.root().join("packages/app");
        hide_from_git(&project).await.unwrap();
        let [task, state] = [
            "packages/app/.refact/tasks/t1/board.yaml",
            "packages/app/.refact/apps/käse/.local/state/shared.json",
        ];
        for path in [task, state] {
            checkout.write(path, "");
            checkout.git(&["add", "--force", path]);
        }
        let [another_state, another_task] = [
            "packages/app/.refact/apps/board/.local/state/shared.json",
            "packages/app/.refact/tasks/t2/board.yaml",
        ];
        for path in [
            another_state,
            another_task,
            "packages/app/.refact/buddy/state.json",
            "packages/app/.refact/trajectories/c1/c1.json",
        ] {
            checkout.write(path, "");
        }
        assert_eq!(checkout.seen_by_git(), [""; 0]);

        hide_from_git(&project).await.unwrap();
        assert_eq!(checkout.seen_by_git(), [another_state, another_task]);
    }

    #[tokio::test]
    async fn the_file_is_renewed_as_long_as_it_has_our_first_line() {
        let checkout = Checkout::new();
        hide_from_git(&checkout.root()).await.unwrap();
        let ours = checkout.read(IGNORED).unwrap();
        let patterns = ours.split_once('\n').unwrap().1;
        // Word for word, because such files are out there.
        let released = "# Written by Refact, so that Undo in JetBrains Air spares your chats. \
                        Delete this line, and Refact leaves the file alone.";
        for old in [
            format!("{released}\n/of-an-older-version/\n"),
            ours.replace('\n', "\r\n"),
        ] {
            checkout.write(IGNORED, &old);
            hide_from_git(&checkout.root()).await.unwrap();
            assert_eq!(checkout.read(IGNORED).unwrap(), ours);
        }
        for theirs in ["", "*.log\n", patterns, &format!("\n{ours}")] {
            checkout.write(IGNORED, theirs);
            hide_from_git(&checkout.root()).await.unwrap();
            assert_eq!(checkout.read(IGNORED).unwrap(), theirs);
        }
    }

    #[tokio::test]
    async fn chats_are_hidden_also_if_git_fails() {
        let checkout = Checkout::new();
        hide_from_git(&checkout.root()).await.unwrap();
        let all = checkout.read(IGNORED).unwrap();
        fs::remove_dir_all(checkout.root().join(".refact")).unwrap();
        checkout.write(".git/config", "broken");
        hide_from_git(&checkout.root()).await.unwrap();
        assert_eq!(checkout.read(IGNORED).unwrap(), all);
    }

    #[tokio::test]
    async fn agents_that_start_at_once_do_not_disturb_each_other() {
        let checkout = Checkout::new();
        let root = checkout.root();
        for done in futures::future::join_all((0..8).map(|_| hide_from_git(&root))).await {
            done.unwrap();
        }
        let left: Vec<_> = fs::read_dir(root.join(".refact"))
            .unwrap()
            .map(|file| file.unwrap().file_name())
            .collect();
        assert_eq!(left, [".gitignore"]);
        assert_eq!(checkout.seen_by_git(), [""; 0]);
    }

    #[tokio::test]
    async fn a_folder_without_git_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        hide_from_git(dir.path()).await.unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_and_files_in_the_way_are_left_alone() {
        use std::os::unix::fs::symlink;

        let checkout = Checkout::new();
        let root = checkout.root();
        checkout.write("elsewhere/file", "mine\n");
        symlink(root.join("elsewhere"), root.join(".refact")).unwrap();
        hide_from_git(&root).await.unwrap();
        assert_eq!(checkout.read("elsewhere/.gitignore"), None);

        fs::remove_file(root.join(".refact")).unwrap();
        checkout.write(".refact", "mine\n");
        hide_from_git(&root).await.unwrap();
        assert_eq!(checkout.read(".refact").unwrap(), "mine\n");

        fs::remove_file(root.join(".refact")).unwrap();
        fs::create_dir(root.join(".refact")).unwrap();
        symlink(root.join("elsewhere/file"), root.join(IGNORED)).unwrap();
        hide_from_git(&root).await.unwrap();
        assert_eq!(checkout.read("elsewhere/file").unwrap(), "mine\n");
    }
}
