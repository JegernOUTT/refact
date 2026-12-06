//! Ordered, caller-supplied skill directories. No home or workspace probing here.

use std::path::{Path, PathBuf};

use refact_ext_common::config_dirs::source_for_dir;
pub use refact_ext_common::config_dirs::ExtDirs;

use crate::CommandSource;

/// Roots ordered from lowest to highest precedence; later valid candidates win.
#[derive(Debug, Clone, Default)]
pub struct SkillRoots(pub Vec<SkillRoot>);

/// A directory directly containing skill packs, not an extension config directory.
#[derive(Debug, Clone)]
pub struct SkillRoot {
    pub path: PathBuf,
    pub source: CommandSource,
    pub(crate) boundary: PathBuf,
}

impl SkillRoot {
    /// Explicitly configured roots may be canonicalized as the trusted boundary itself.
    pub fn new(path: PathBuf, source: CommandSource) -> Self {
        Self {
            boundary: path.clone(),
            path,
            source,
        }
    }

    /// Standard roots must resolve under the supplied checkout, home, or config directory.
    pub fn within(path: PathBuf, boundary: &Path, source: CommandSource) -> Self {
        Self {
            path,
            boundary: boundary.to_path_buf(),
            source,
        }
    }
}

impl From<&ExtDirs> for SkillRoots {
    fn from(dirs: &ExtDirs) -> Self {
        Self(
            dirs.all_dirs_in_order()
                .into_iter()
                .map(|dir| {
                    let mut source = source_for_dir(dir, &dirs.global_dirs, &dirs.installed_dirs);
                    let parent = dir
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(dir);
                    if dir.file_name().is_some_and(|name| name == ".agents")
                        && !dirs.installed_dirs.contains(dir)
                    {
                        source = if dirs.global_dirs.contains(dir) {
                            CommandSource::GlobalAgents
                        } else {
                            CommandSource::ProjectAgents(parent.to_owned())
                        };
                    }
                    let boundary = match &source {
                        CommandSource::ProjectClaude(_)
                        | CommandSource::GlobalClaude
                        | CommandSource::ProjectAgents(_)
                        | CommandSource::GlobalAgents => parent,
                        _ => dir,
                    };
                    SkillRoot::within(dir.join("skills"), boundary, source)
                })
                .collect(),
        )
    }
}
