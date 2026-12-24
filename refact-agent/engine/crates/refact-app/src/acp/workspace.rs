//! Which project a directory belongs to.

use std::path::{Path, PathBuf};

use refact_acp::backend::{BackendError, Worktree};
use refact_lsp::files_correction::RegisteredWorktreePathMapping;
use refact_lsp::worktrees::service::{adopted_worktree_id, linked_worktree};
use serde::Deserialize;

/// A project as the daemon lists it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct KnownProject {
    pub id: String,
    pub root: PathBuf,
    /// The user stopped it.
    #[serde(default)]
    pub automation_suspended: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Target {
    /// Absent when `root` is not a project yet.
    pub project: Option<KnownProject>,
    pub root: PathBuf,
    pub worktree: Option<Worktree>,
    /// Refact did not create the worktree, so its engine may not know it.
    pub is_foreign: bool,
}

pub fn canonical(cwd: &Path) -> Result<PathBuf, BackendError> {
    let refused = |reason: String| Err(BackendError::InvalidDirectory(reason));
    if !cwd.is_absolute() {
        return refused(format!("{} is not an absolute path", cwd.display()));
    }
    if !cwd.is_dir() {
        return refused(format!("{} is not a directory", cwd.display()));
    }
    refact_lsp::privacy::resolve_submitted_workspace_root(&crate::daemon::paths::cache_root(), cwd)
        .or_else(refused)
}

/// Whether `root` may become a project. A home directory or what contains one is far more than
/// that, but it is what editors send when no folder is open. Paths are canonical.
pub fn check_new_root(root: &Path, home: Option<&Path>) -> Result<(), BackendError> {
    if root.parent().is_some() && !home.is_some_and(|home| home.starts_with(root)) {
        return Ok(());
    }
    Err(BackendError::InvalidDirectory(format!(
        "Refact does not take all of {} as a project. Open the folder that you want to work in, and start a new session there.",
        root.display()
    )))
}

/// `cwd` and all roots are canonical. The folder of an adopted worktree may be gone.
pub fn resolve(
    cwd: &Path,
    known: &[KnownProject],
    worktrees: &[RegisteredWorktreePathMapping],
    home: Option<&Path>,
) -> Target {
    let is_gone = !cwd.is_dir();
    let registered = worktrees
        .iter()
        // An adopted one that exists may be something else by now. Git knows.
        .filter(|worktree| cwd.starts_with(&worktree.root) && (is_gone || !worktree.adopted))
        .max_by_key(|worktree| worktree.root.components().count());
    if let Some(worktree) = registered {
        let id = if worktree.adopted {
            Some(adopted_worktree_id(&worktree.root))
        } else {
            let name = worktree.root.file_name().and_then(|name| name.to_str());
            name.map(str::to_owned)
        };
        return Target {
            worktree: id.map(|id| Worktree {
                id,
                root: worktree.root.clone(),
            }),
            // The engine of the source project serves its worktrees, and no second one may.
            ..in_checkout(&worktree.source_root, known)
        };
    }
    let own = in_checkout(cwd, known);
    if own.project.is_some() {
        return own;
    }
    in_main_checkout(cwd, known, home).unwrap_or(own)
}

/// The nearest project of the checkout, or a new one at `path`.
fn in_checkout(path: &Path, known: &[KnownProject]) -> Target {
    let project = known
        .iter()
        .find(|project| project.root == path)
        .or_else(|| {
            let checkout = git_checkout(path)?;
            known
                .iter()
                .filter(|project| {
                    path.starts_with(&project.root) && git_checkout(&project.root) == Some(checkout)
                })
                .max_by_key(|project| project.root.components().count())
        })
        .cloned();
    Target {
        root: project
            .as_ref()
            .map_or_else(|| path.to_path_buf(), |project| project.root.clone()),
        project,
        worktree: None,
        is_foreign: false,
    }
}

/// A linked worktree works for the project that has the same place in the main checkout.
fn in_main_checkout(cwd: &Path, known: &[KnownProject], home: Option<&Path>) -> Option<Target> {
    let linked = linked_worktree(cwd)?;
    check_new_root(&linked.main, home).ok()?;
    // Not `join`, which ends in a slash for the top itself.
    let folder_in = |top: &Path, folder: &Path| -> PathBuf { top.iter().chain(folder).collect() };
    let same_place = folder_in(&linked.main, cwd.strip_prefix(&linked.top).ok()?);
    // The main checkout may lack the folder, or have another repository there.
    let place = same_place.ancestors().find(|folder| {
        git_checkout(folder) == Some(&linked.main)
            && dunce::canonicalize(folder).is_ok_and(|real| real == *folder)
    })?;
    let target = in_checkout(place, known);
    let root = folder_in(&linked.top, target.root.strip_prefix(&linked.main).ok()?);
    Some(Target {
        worktree: Some(Worktree {
            id: adopted_worktree_id(&root),
            root,
        }),
        is_foreign: true,
        ..target
    })
}

/// The nearest directory with a `.git`, which is a file in linked worktrees and submodules.
fn git_checkout(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|dir| dir.join(".git").symlink_metadata().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(root: &Path) -> KnownProject {
        KnownProject {
            id: root.file_name().unwrap().to_str().unwrap().to_owned(),
            root: root.to_path_buf(),
            automation_suspended: false,
        }
    }

    #[test]
    fn a_directory_belongs_to_the_nearest_project_of_its_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let at = |path: &str| dir.path().join(path);
        for path in [
            "repo/.git",
            "repo/packages/app/src",
            "repo/nested/.git",
            "repo/submodule/src",
            "repo/linked/src",
            "plain/sub",
        ] {
            std::fs::create_dir_all(at(path)).unwrap();
        }
        for path in ["repo/submodule/.git", "repo/linked/.git"] {
            std::fs::write(at(path), "gitdir: elsewhere\n").unwrap();
        }
        let projects = [
            known(&at("repo")),
            known(&at("repo/packages/app")),
            known(&at("plain")),
        ];
        for (cwd, owner) in [
            ("repo", Some("repo")),
            ("repo/packages", Some("repo")),
            ("repo/packages/app/src", Some("app")),
            ("plain", Some("plain")),
            // Another checkout, or none at all, is a project of its own.
            ("repo/nested", None),
            ("repo/submodule/src", None),
            ("repo/linked/src", None),
            ("plain/sub", None),
        ] {
            let target = resolve(&at(cwd), &projects, &[], None);
            assert_eq!(
                target.project.as_ref().map(|p| p.id.as_str()),
                owner,
                "{cwd}"
            );
            assert_eq!(
                target.root,
                target.project.map_or_else(|| at(cwd), |p| p.root)
            );
            assert_eq!(target.worktree, None);
        }
    }

    #[test]
    fn a_worktree_of_refact_belongs_to_its_source_project() {
        let dir = tempfile::tempdir().unwrap();
        let at = |path: &str| dir.path().join(path);
        let worktrees = [RegisteredWorktreePathMapping {
            root: at("cache/0123456789abcdef/one"),
            source_root: at("repo"),
            copy_of: at("repo"),
            adopted: false,
        }];
        std::fs::create_dir_all(at("cache/0123456789abcdef/one/src")).unwrap();
        // Even when somebody registered the worktree itself.
        let projects = [known(&at("cache/0123456789abcdef/one")), known(&at("repo"))];
        for (projects, id) in [(&projects[..], Some("repo")), (&projects[..1], None)] {
            let cwd = at("cache/0123456789abcdef/one/src");
            let target = resolve(&cwd, projects, &worktrees, None);
            assert_eq!(target.project.map(|p| p.id).as_deref(), id);
            assert_eq!(target.root, at("repo"));
            assert_eq!(
                target.worktree,
                Some(Worktree {
                    id: "one".into(),
                    root: at("cache/0123456789abcdef/one"),
                })
            );
        }
        let sibling = resolve(
            &at("cache/0123456789abcdef/one-more"),
            &projects,
            &worktrees,
            None,
        );
        assert_eq!((sibling.project, sibling.worktree), (None, None));
    }

    /// A repository with a project in a subfolder, and a worktree that an editor made of it.
    struct Repository(tempfile::TempDir);

    impl Repository {
        fn new() -> Self {
            let repository = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir_all(repository.at("main/apps/shop/src")).unwrap();
            std::fs::write(repository.at("main/apps/shop/src/main.py"), "").unwrap();
            repository.git("main", &["init", "--quiet"]);
            repository.git("main", &["add", "."]);
            repository.git("main", &["commit", "--quiet", "-m", "initial"]);
            repository.git("main", &["worktree", "add", "--quiet", "../trees/robin"]);
            repository
        }

        fn at(&self, path: &str) -> PathBuf {
            dunce::canonicalize(self.0.path()).unwrap().join(path)
        }

        fn git(&self, folder: &str, args: &[&str]) {
            let identity = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
            let output = std::process::Command::new("git")
                .args(identity)
                .args(["-c", "protocol.file.allow=always"])
                .args(args)
                .current_dir(self.at(folder))
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        }

        fn known(&self, projects: &[&str]) -> Vec<KnownProject> {
            projects.iter().map(|path| known(&self.at(path))).collect()
        }
    }

    #[test]
    fn a_worktree_of_an_editor_belongs_to_the_project_of_its_main_checkout() {
        let repository = Repository::new();
        let at = |path: &str| repository.at(path);
        std::fs::create_dir_all(at("trees/robin/new/folder")).unwrap();
        repository.git("main", &["worktree", "add", "--quiet", ".worktrees/wren"]);
        for (cwd, projects, root, tree) in [
            ("trees/robin", &["main"][..], "main", "trees/robin"),
            ("trees/robin/apps/shop", &["main"], "main", "trees/robin"),
            (
                "trees/robin/apps/shop/src",
                &["main", "main/apps/shop"],
                "main/apps/shop",
                "trees/robin/apps/shop",
            ),
            (
                "main/.worktrees/wren",
                &["main"],
                "main",
                "main/.worktrees/wren",
            ),
            // Projects that Refact does not know yet.
            ("trees/robin", &[], "main", "trees/robin"),
            (
                "trees/robin/apps/shop",
                &[],
                "main/apps/shop",
                "trees/robin/apps/shop",
            ),
            ("trees/robin/new/folder", &[], "main", "trees/robin"),
        ] {
            let projects = repository.known(projects);
            let target = resolve(&at(cwd), &projects, &[], Some(&at("home")));
            let owner = projects.iter().find(|project| project.root == at(root));
            assert_eq!(target.project.as_ref(), owner, "{cwd}");
            // Letter by letter, for the daemon and the engine get them as text.
            assert_eq!(target.root.as_os_str(), at(root).as_os_str(), "{cwd}");
            let worktree = target.worktree.unwrap();
            assert_eq!(worktree.root.as_os_str(), at(tree).as_os_str(), "{cwd}");
            assert_eq!(worktree.id, adopted_worktree_id(&at(tree)));
            assert!(target.is_foreign);
        }
    }

    #[test]
    fn some_worktrees_stay_projects_of_their_own() {
        let repository = Repository::new();
        let at = |path: &str| repository.at(path);
        repository.git(".", &["clone", "--quiet", "--bare", "main", "bare.git"]);
        repository.git("bare.git", &["worktree", "add", "--quiet", "../trees/bare"]);
        repository.git(
            "main",
            &["submodule", "--quiet", "add", "../bare.git", "sub"],
        );
        repository.git(".", &["clone", "--quiet", "main", "trees/robin/clone"]);
        let own = |cwd: &str, projects: &[&str], home: &str| {
            let target = resolve(&at(cwd), &repository.known(projects), &[], Some(&at(home)));
            assert_eq!((target.worktree, target.is_foreign), (None, false), "{cwd}");
            target.root
        };
        for cwd in ["trees/bare", "main/sub", "trees/robin/clone"] {
            assert_eq!(own(cwd, &["main"], "home"), at(cwd));
        }
        // The user has the folder in Refact.
        let projects = ["main", "trees/robin"];
        assert_eq!(
            own("trees/robin/apps", &projects, "home"),
            at("trees/robin")
        );
        // Nobody wants a chat in all of the home directory.
        for home in ["main", "main/apps"] {
            assert_eq!(own("trees/robin", &["main"], home), at("trees/robin"));
        }
        std::fs::rename(at("main"), at("moved")).unwrap();
        assert_eq!(own("trees/robin", &["main"], "home"), at("trees/robin"));
    }

    #[test]
    fn chats_are_found_while_the_folder_of_their_worktree_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let at = |path: &str| dir.path().join(path);
        std::fs::create_dir_all(at("main/.git")).unwrap();
        std::fs::create_dir_all(at("main/.worktrees")).unwrap();
        let known = [known(&at("main"))];
        let left = |root: &str| RegisteredWorktreePathMapping {
            root: at(root),
            source_root: at("main"),
            copy_of: at("main"),
            adopted: true,
        };
        let worktrees = [left("trees/robin"), left("main/.worktrees/wren")];
        for tree in ["trees/robin", "main/.worktrees/wren"] {
            let target = resolve(&at(tree), &known, &worktrees, None);
            assert_eq!(target.project.as_ref(), Some(&known[0]));
            assert_eq!(target.worktree.unwrap().root, at(tree));
        }
        // Something else has taken its place.
        std::fs::create_dir_all(at("trees/robin")).unwrap();
        let target = resolve(&at("trees/robin"), &known, &worktrees, None);
        assert_eq!((target.project, target.worktree), (None, None));
    }

    #[test]
    fn a_home_directory_and_what_contains_it_are_no_projects() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home/ada");
        let above = home.ancestors().collect::<Vec<_>>();
        assert!(above.len() > 3);
        for root in above {
            let Err(BackendError::InvalidDirectory(reason)) = check_new_root(root, Some(&home))
            else {
                panic!("{root:?}");
            };
            assert!(reason.contains("Open the folder"), "{reason}");
        }
        for root in ["home/ada/notes", "home/adam", "work"] {
            let root = dir.path().join(root);
            assert_eq!(check_new_root(&root, Some(&home)), Ok(()), "{root:?}");
        }
        assert_eq!(check_new_root(&home, None), Ok(()));
        let top = home.ancestors().last().unwrap();
        assert!(check_new_root(top, None).is_err());
    }

    #[test]
    fn only_existing_absolute_directories_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "").unwrap();
        for path in [
            Path::new("relative"),
            &dir.path().join("file"),
            &dir.path().join("gone"),
        ] {
            assert!(
                matches!(canonical(path), Err(BackendError::InvalidDirectory(_))),
                "{path:?}"
            );
        }
        let spelled = dir.path().join("x").join("..");
        std::fs::create_dir(dir.path().join("x")).unwrap();
        assert_eq!(
            canonical(&spelled).unwrap(),
            dunce::canonicalize(dir.path()).unwrap()
        );
    }
}
