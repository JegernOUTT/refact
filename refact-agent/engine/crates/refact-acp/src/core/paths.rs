//! The session's directory under the name the client gave it. Refact resolves symbolic links and the
//! client does not, so without this an editor would not recognize its own files.

use std::path::{is_separator, Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::backend::Workspace;
use crate::client::{Client, FileError, Form, FormReply, PermissionReply, PermissionRequest};
use crate::features::Features;
use crate::ids::SessionId;
use crate::update::{Block, Task, TerminalEvent, ToolContent, ToolUpdate, Update};

/// Whether both name the same directory.
pub(super) fn is_same(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Where a session works.
pub(super) struct Folder<'a> {
    /// With Refact's names.
    pub(super) workspace: &'a Workspace,
    pub(super) paths: Option<&'a Paths>,
}

impl Folder<'_> {
    /// The file or folder of the project that the user means, under Refact's name for it. Only a name
    /// with a slash means a folder, because many words are called like one.
    pub(super) fn find(&self, name: &str) -> Option<PathBuf> {
        let is_name = |part| matches!(part, Component::Normal(_));
        if !Path::new(name).components().any(is_name) {
            return None;
        }
        let mut path = PathBuf::new();
        for part in self.workspace.cwd.join(name).components() {
            match part {
                Component::ParentDir => {
                    path.pop();
                }
                part => path.push(part),
            }
        }
        if let Some(paths) = self.paths {
            path = renamed(&path, &paths.given, &paths.real).unwrap_or(path);
        }
        let is_folder = name.contains(is_separator) && path.is_dir();
        ((is_folder || path.is_file()) && self.has(&path)).then_some(path)
    }

    /// Whether the path is in the project, or where the session works, and spelled as on the disk.
    fn has(&self, path: &Path) -> bool {
        let Workspace {
            project,
            cwd,
            worktree,
        } = self.workspace;
        let worktree = worktree.iter().map(|worktree| &worktree.root);
        let roots: Vec<_> = [&project.root, cwd].into_iter().chain(worktree).collect();
        let Some(root) = roots.iter().find(|root| path.starts_with(root)) else {
            return false;
        };
        let mut names = path.ancestors().take_while(|path| path != *root);
        // A symbolic link can lead out of it.
        let Ok(real) = path.canonicalize() else {
            return false;
        };
        let holds = |root: &&PathBuf| root.canonicalize().is_ok_and(|root| real.starts_with(root));
        roots.iter().any(holds) && names.all(is_spelled_so)
    }
}

/// A disk that ignores case finds a file by other names, too.
fn is_spelled_so(path: &Path) -> bool {
    let folder = path.parent().and_then(|folder| folder.read_dir().ok());
    let mut entries = folder.into_iter().flatten().flatten();
    entries.any(|entry| Some(entry.file_name().as_os_str()) == path.file_name())
}

/// One directory with two names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Paths {
    /// The client's name.
    given: PathBuf,
    /// Refact's name.
    real: PathBuf,
}

fn renamed(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    Some(if rest.as_os_str().is_empty() {
        to.to_owned()
    } else {
        to.join(rest)
    })
}

impl Paths {
    /// `None` when both sides use the same name.
    pub(super) fn new(given: &Path, real: &Path) -> Option<Self> {
        if given == real || !is_same(given, real) {
            return None;
        }
        // The link may be further up, and then it is also the way to the files next to `given`.
        let (mut given, mut real) = (given, real);
        while let (Some(above_given), Some(above_real)) = (given.parent(), real.parent()) {
            if given.file_name() != real.file_name() || !is_same(above_given, above_real) {
                break;
            }
            (given, real) = (above_given, above_real);
        }
        Some(Self {
            given: given.to_owned(),
            real: real.to_owned(),
        })
    }

    pub(super) fn show(&self, path: &mut PathBuf) {
        if let Some(shown) = renamed(path, &self.real, &self.given) {
            *path = shown;
        }
    }

    fn show_uri(&self, uri: &mut String) {
        rename_uri(uri, &self.real, &self.given);
    }

    fn show_block(&self, block: &mut Block) {
        match block {
            Block::Link(link) => self.show_uri(&mut link.uri),
            Block::Resource {
                uri, ..
            } => self.show_uri(uri),
            Block::Text(_)
            | Block::Image {
                ..
            } => {}
        }
    }

    fn show_tool(&self, tool: &mut ToolUpdate) {
        for location in tool.locations.iter_mut().flatten() {
            self.show(&mut location.path);
        }
        for part in tool.content.iter_mut().flatten() {
            match part {
                ToolContent::Diff(diff) => self.show(&mut diff.path),
                ToolContent::Block(block) => self.show_block(block),
                ToolContent::Terminal(_) => {}
            }
        }
        let skill = tool.facts.as_mut().and_then(|facts| facts.skill.as_mut());
        if let Some(path) = skill.and_then(|skill| skill.path.as_mut()) {
            self.show(path);
        }
    }

    fn show_update(&self, update: &mut Update) {
        match update {
            Update::Tool(tool) => self.show_tool(tool),
            Update::Terminal(terminal) => {
                if let TerminalEvent::Started {
                    cwd: Some(cwd), ..
                } = &mut terminal.event
                {
                    self.show(cwd);
                }
            }
            Update::ChildDirectory {
                cwd, ..
            } => self.show(cwd),
            Update::UserMessage(message) => {
                for block in &mut message.blocks {
                    self.show_block(block);
                }
            }
            Update::Media {
                block, ..
            } => self.show_block(block),
            Update::Rewritten {
                blocks, ..
            } => {
                for block in blocks {
                    self.show_block(block);
                }
            }
            Update::Commands(commands) => {
                let skills = commands.iter_mut().filter_map(|c| c.skill.as_mut());
                for path in skills.filter_map(|skill| skill.path.as_mut()) {
                    self.show(path);
                }
            }
            _ => {}
        }
    }

    /// Files that a prompt names, under Refact's names for them.
    pub(super) fn resolve(&self, blocks: &mut [Block]) {
        for block in blocks {
            match block {
                Block::Link(link) => rename_uri(&mut link.uri, &self.given, &self.real),
                Block::Resource {
                    uri, ..
                } => rename_uri(uri, &self.given, &self.real),
                Block::Text(_)
                | Block::Image {
                    ..
                } => {}
            }
        }
    }
}

/// Renames the file a `file:` URI, or a plain path in its place, names. Query and fragment stay.
fn rename_uri(uri: &mut String, from: &Path, to: &Path) {
    let Ok(url) = Url::parse(uri) else {
        if let Some(path) = renamed(Path::new(uri.as_str()), from, to) {
            *uri = path.to_string_lossy().into_owned();
        }
        return;
    };
    let path = (url.scheme() == "file")
        .then(|| url.to_file_path().ok())
        .flatten();
    let renamed = path
        .and_then(|path| renamed(&path, from, to))
        .and_then(|path| Url::from_file_path(path).ok());
    if let Some(mut renamed) = renamed {
        renamed.set_query(url.query());
        renamed.set_fragment(url.fragment());
        *uri = renamed.into();
    }
}

/// The client of one session, which hears its own names for files.
pub(super) struct Renaming {
    pub(super) client: Arc<dyn Client>,
    pub(super) paths: Paths,
}

#[async_trait]
impl Client for Renaming {
    fn features(&self) -> &Features {
        self.client.features()
    }

    fn update(&self, session: &SessionId, mut update: Update) {
        self.paths.show_update(&mut update);
        self.client.update(session, update);
    }

    fn has_child(&self, child: &SessionId) -> bool {
        self.client.has_child(child)
    }

    fn open_tasks(&self, session: &SessionId) -> Vec<Task> {
        self.client.open_tasks(session)
    }

    async fn ask_permission(
        &self,
        mut request: PermissionRequest,
        withdrawn: CancellationToken,
    ) -> PermissionReply {
        self.paths.show_tool(&mut request.tool);
        self.client.ask_permission(request, withdrawn).await
    }

    async fn ask(&self, form: Form, withdrawn: CancellationToken) -> FormReply {
        self.client.ask(form, withdrawn).await
    }

    async fn read_text_file(&self, session: &SessionId, path: &Path) -> Result<String, FileError> {
        let mut path = path.to_owned();
        self.paths.show(&mut path);
        self.client.read_text_file(session, &path).await
    }

    async fn write_text_file(
        &self,
        session: &SessionId,
        path: &Path,
        text: &str,
    ) -> Result<(), FileError> {
        let mut path = path.to_owned();
        self.paths.show(&mut path);
        self.client.write_text_file(session, &path, text).await
    }
}
