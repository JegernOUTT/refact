//! Which files a prompt changed.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use super::session::Session;
use crate::records::is_record;
use crate::update::{ChangedFiles, ChildAgent};

impl Session {
    /// Files in the session's directory that the work after this message changed for certain, with
    /// that of the child agents it started.
    pub(super) fn changed_files(&self, since: Option<&str>) -> ChangedFiles {
        let Some(since) = since else {
            // The message never reached the conversation.
            return ChangedFiles::default();
        };
        let (mut files, calls) = self.chat.changed_files(Some(since));
        let started = |agent: &&ChildAgent| {
            let call = agent.tool_id.as_deref();
            call.is_some_and(|call| calls.contains(call))
        };
        let mut agents: Vec<_> = self.chat.view().agents.iter().filter(started).collect();
        let mut seen = HashSet::new();
        while let Some(agent) = agents.pop() {
            let Some((id, child)) = agent
                .session
                .as_ref()
                .filter(|id| seen.insert(*id))
                .and_then(|id| self.children.get_key_value(id))
            else {
                continue;
            };
            files.extend(child.chat.changed_files(None).0);
            let own = child.chat.view().agents.iter();
            agents.extend(own.filter(|agent| agent.parent == *id));
        }
        self.in_the_directory(files)
    }

    /// A file outside of it counts as missing, a record of Refact's own does not.
    fn in_the_directory(&self, found: ChangedFiles) -> ChangedFiles {
        let cwd = &self.workspace.cwd;
        let project = &self.workspace.project.root;
        let mut files = ChangedFiles {
            cut: found.cut,
            ..ChangedFiles::default()
        };
        for path in found.paths {
            let mut path = normalized(&path);
            if path.strip_prefix(project).is_ok_and(is_record) {
                continue;
            }
            if !path.starts_with(cwd) || path == *cwd {
                files.cut = true;
                continue;
            }
            if let Some(paths) = &self.paths {
                paths.show(&mut path);
            }
            files.paths.insert(path);
        }
        files
    }
}

/// Without `.` and `..`. The file may be gone, so the file system cannot tell.
fn normalized(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            part => plain.push(part),
        }
    }
    plain
}
