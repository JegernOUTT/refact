//! Deterministic resolution of explicit skill sources. Network, credentials and
//! the choice of filesystem boundary belong to the caller.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::{Host, Url};

use crate::{CommandSource, ResolvedSkill, MAX_SKILL_BYTES};
use crate::catalog::ResolutionCandidate;
use crate::metadata::{parse_skill, split_frontmatter};

pub const INSTALL_RECEIPT_FILE: &str = ".refact-skill-install.json";
pub const MAX_TREE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TREE_ENTRIES: usize = 2048;
pub const MAX_PACKS: usize = 256;
pub const MAX_PAGE_SIZE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceError {
    InvalidSource,
    UnsupportedTransport,
    DirectPackRequired,
    UnsafePath,
    LimitExceeded,
    NotFound,
    InvalidPack,
    Ambiguous,
    StaleCandidate,
    Disabled,
    NotCached,
    NotAllowed,
    Unavailable,
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSource => "invalid skill source, Git ref, or selector",
            Self::UnsupportedTransport => "unsupported skill source transport (use HTTPS Git, a direct HTTPS skill pack, or a workspace directory)",
            Self::DirectPackRequired => "no supported skill content found; use a direct SKILL.md, ZIP, or Git repository URL",
            Self::UnsafePath => "source contains an unsafe path or non-regular entry",
            Self::LimitExceeded => "skill source exceeds inspection limits; select a smaller subdirectory",
            Self::NotFound => "skill source or pack not found",
            Self::InvalidPack => "SKILL.md did not pass pack validation",
            Self::Ambiguous => "multiple skills found; inspect and pass an exact candidate_id",
            Self::StaleCandidate => "candidate does not match this source revision; inspect it again",
            Self::Disabled => "skill source is disabled",
            Self::NotCached => "catalog source is not cached; refresh it explicitly in the marketplace",
            Self::NotAllowed => "skill source is not allowed by network or workspace policy",
            Self::Unavailable => "skill source is unavailable",
        })
    }
}
impl std::error::Error for SourceError {}

/// Model-facing selector. Git refs and subdirectories are explicit; default
/// refs are resolved to a concrete commit before reporting candidates.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRequest {
    pub source: String,
    #[serde(default)]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PackSource {
    Marketplace {
        id: String,
        item: Option<String>,
    },
    Local {
        path: String,
    },
    Git {
        repository: Url,
        git_ref: Option<String>,
        path: String,
    },
    Bundle {
        url: Url,
        path: String,
    },
}

impl PackSource {
    pub fn remote_url(&self) -> Option<&Url> {
        match self {
            Self::Git {
                repository, ..
            } => Some(repository),
            Self::Bundle {
                url, ..
            } => Some(url),
            _ => None,
        }
    }

    pub fn from_locator(locator: &ResolutionCandidate) -> Result<Self, SourceError> {
        match locator {
            ResolutionCandidate::GitTreeSkill {
                repository,
                commit,
                path,
            } => SourceRequest {
                source: repository.clone(),
                git_ref: Some(commit.clone()),
                path: Some(path.clone()),
            }
            .parse(),
            ResolutionCandidate::GitHubSkillUrl {
                url,
            } => {
                let url = https_url(url)?;
                let parts: Vec<_> = url
                    .path_segments()
                    .ok_or(SourceError::InvalidSource)?
                    .collect();
                if url.host_str() != Some("github.com") || parts.len() < 5 || parts[2] != "tree" {
                    return Err(SourceError::InvalidSource);
                }
                SourceRequest {
                    source: format!("https://github.com/{}/{}", parts[0], parts[1]),
                    git_ref: Some(parts[3].into()),
                    path: Some(parts[4..].join("/")),
                }
                .parse()
            }
            // ClawHub's documented /api/v1/download endpoint is constructed by
            // the engine's fixed-origin adapter, not from a provider URL.
            ResolutionCandidate::ClawHubVersion {
                ..
            } => Err(SourceError::UnsupportedTransport),
        }
    }
}

fn atom(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !matches!(value, "." | "..")
}

pub fn marketplace_id(id: &str, item: &str) -> String {
    format!("marketplace:{id}/{item}")
}

impl SourceRequest {
    pub fn parse(&self) -> Result<PackSource, SourceError> {
        let raw = &self.source;
        if raw.is_empty()
            || raw.len() > 1024
            || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(SourceError::InvalidSource);
        }
        let path = self.path.as_deref().unwrap_or("");
        check_path(path, true)?;
        if let Some(id) = raw.strip_prefix("marketplace:") {
            if self.git_ref.is_some() || self.path.is_some() {
                return Err(SourceError::InvalidSource);
            }
            let (id, item) = id
                .split_once('/')
                .map_or((id, None), |(id, item)| (id, Some(item)));
            if !atom(id) || item.is_some_and(|item| !atom(item)) {
                return Err(SourceError::InvalidSource);
            }
            return Ok(PackSource::Marketplace {
                id: id.into(),
                item: item.map(str::to_owned),
            });
        }
        if raw.starts_with("https://") {
            let url = https_url(raw)?;
            let git_ref = self.git_ref.as_deref();
            if git_ref.is_some_and(|r| !valid_ref(r)) {
                return Err(SourceError::InvalidSource);
            }
            if git_ref.is_none() && self.path.is_none() {
                if let Some(locator) = git_web_locator(&url)? {
                    return Ok(locator);
                }
            }
            if git_ref.is_some() || url.path().trim_end_matches('/').ends_with(".git") {
                return Ok(PackSource::Git {
                    repository: url,
                    git_ref: self.git_ref.clone(),
                    path: path.into(),
                });
            }
            // No suffix is required. The engine validates the received bytes as ZIP or SKILL.md,
            // or recognizes a smart Git repository via the pinned transport.
            return Ok(PackSource::Bundle {
                url,
                path: path.into(),
            });
        }
        if raw.contains(':') || raw.starts_with(['/', '~', '\\']) {
            return Err(SourceError::UnsupportedTransport);
        }
        if self.git_ref.is_some() || self.path.is_some() {
            return Err(SourceError::InvalidSource);
        }
        if raw == "./" {
            return Ok(PackSource::Local {
                path: String::new(),
            });
        }
        let raw = raw.strip_prefix("./").unwrap_or(raw);
        if raw == "." {
            return Ok(PackSource::Local {
                path: String::new(),
            });
        }
        check_path(raw, false)?;
        Ok(PackSource::Local {
            path: raw.to_owned(),
        })
    }
}

pub(crate) fn valid_ref(value: &str) -> bool {
    value == "HEAD"
        || (!value.starts_with('-')
            && !value.contains("..")
            && value.len() <= 200
            && value.split('/').all(|p| {
                atom(p) && !p.starts_with('.') && !p.ends_with('.') && !p.ends_with(".lock")
            }))
}

pub fn https_url(raw: &str) -> Result<Url, SourceError> {
    let url = Url::parse(raw).map_err(|_| SourceError::InvalidSource)?;
    if url.scheme() != "https" || !matches!(url.host(), Some(Host::Domain(_))) {
        return Err(SourceError::UnsupportedTransport);
    }
    if raw.len() > 2048
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || raw.contains(['@', '\\'])
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || raw.split('/').any(|part| {
            let part = part.to_ascii_lowercase().replace("%2e", ".");
            matches!(part.as_str(), "." | "..")
                || part.contains("%2f")
                || part.contains("%5c")
                || part.contains("%00")
        })
    {
        return Err(SourceError::InvalidSource);
    }
    Ok(url)
}

/// Common Git forge link layouts. A file link must name SKILL.md; treat it as the
/// containing directory of a Git pack, not as a request to crawl a web page.
fn git_web_locator(url: &Url) -> Result<Option<PackSource>, SourceError> {
    let parts: Vec<_> = url
        .path_segments()
        .ok_or(SourceError::InvalidSource)?
        .collect();
    let (repo_end, kind, ref_at) = if let Some(i) = parts.iter().position(|p| *p == "-") {
        if i < 2 || !matches!(parts.get(i + 1), Some(&"tree") | Some(&"blob")) {
            return Ok(None);
        }
        (i, parts[i + 1], i + 2)
    } else if parts.len() >= 5
        && parts[2] == "src"
        && matches!(parts[3], "branch" | "tag" | "commit")
    {
        (2, "src", 4)
    } else if parts.len() >= 4 && matches!(parts[2], "tree" | "blob") {
        (2, parts[2], 3)
    } else {
        return Ok(None);
    };
    if !parts[..repo_end].iter().all(|part| atom(part)) {
        return Err(SourceError::InvalidSource);
    }
    let reference = parts
        .get(ref_at)
        .filter(|r| valid_ref(r))
        .ok_or(SourceError::InvalidSource)?;
    let mut tail = &parts[ref_at + 1..];
    if tail.last() == Some(&"") {
        tail = &tail[..tail.len() - 1];
    }
    if tail.last() == Some(&"SKILL.md") {
        tail = &tail[..tail.len() - 1];
    } else if kind == "blob" {
        return Err(SourceError::InvalidSource);
    }
    let path = tail.join("/");
    check_path(&path, true)?;
    let mut repo = url.clone();
    repo.set_path(&format!("/{}", parts[..repo_end].join("/")));
    let git_ref = match (kind, parts.get(3)) {
        ("src", Some(&"tag")) => format!("refs/tags/{reference}"),
        ("src", Some(&"branch")) => format!("refs/heads/{reference}"),
        _ => reference.to_string(),
    };
    Ok(Some(PackSource::Git {
        repository: repo,
        git_ref: Some(git_ref),
        path,
    }))
}

/// Platform-independent path grammar used before any materialization. Reject
/// archive traversal, Git control files, and Windows reinterpretation.
pub fn check_path(path: &str, allow_empty: bool) -> Result<(), SourceError> {
    if path.is_empty() && allow_empty {
        return Ok(());
    }
    if path.len() <= 512
        && path.split('/').count() <= 16
        && path.split('/').all(|p| {
            let stem = p.split('.').next().unwrap_or_default().to_ascii_lowercase();
            !p.is_empty()
                && !matches!(p, "." | "..")
                && !p.eq_ignore_ascii_case(".git")
                && !p.ends_with([' ', '.'])
                && !p.chars().any(|c| {
                    c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '|' | '?' | '*' | '"')
                })
                && !matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
                && !(stem.len() == 4
                    && (stem.starts_with("com") || stem.starts_with("lpt"))
                    && stem.as_bytes()[3].is_ascii_digit())
        })
    {
        Ok(())
    } else {
        Err(SourceError::UnsafePath)
    }
}

/// An in-memory tree from a bounded transport. Drop all environment and VCS
/// metadata on the transport side; only regular files may be added here.
#[derive(Default)]
pub struct SourceTree {
    files: BTreeMap<String, Vec<u8>>,
    installed_dirs: std::collections::BTreeSet<String>,
    executable: std::collections::BTreeSet<String>,
    folded: std::collections::HashMap<String, String>,
    total: usize,
}

impl SourceTree {
    pub fn file(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(Vec::as_slice)
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Explicit directories captured when reading an installed tree.
    pub fn installed_dirs(&self) -> impl Iterator<Item = &str> {
        self.installed_dirs.iter().map(String::as_str)
    }

    pub fn insert(&mut self, path: String, bytes: Vec<u8>) -> Result<(), SourceError> {
        self.insert_regular(path, bytes, false)
    }

    pub fn is_executable(&self, path: &str) -> bool {
        self.executable.contains(path)
    }

    pub fn insert_regular(
        &mut self,
        path: String,
        bytes: Vec<u8>,
        executable: bool,
    ) -> Result<(), SourceError> {
        check_path(&path, false)?;
        if self.files.len() >= MAX_TREE_ENTRIES || bytes.len() > MAX_TREE_BYTES - self.total {
            return Err(SourceError::LimitExceeded);
        }
        let mut end = path.len();
        loop {
            let prefix = &path[..end];
            match self.folded.entry(prefix.to_lowercase()) {
                std::collections::hash_map::Entry::Occupied(e) if e.get() != prefix => {
                    return Err(SourceError::UnsafePath)
                }
                _ if end != path.len() && self.files.contains_key(prefix) => {
                    return Err(SourceError::UnsafePath)
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(prefix.into());
                }
                _ => (),
            }
            let Some(parent) = prefix.rfind('/') else {
                break;
            };
            end = parent;
        }
        let child_prefix = format!("{path}/");
        if self
            .files
            .range(child_prefix.clone()..)
            .next()
            .is_some_and(|(p, _)| p.starts_with(&child_prefix))
            || self.files.contains_key(&path)
        {
            return Err(SourceError::UnsafePath);
        }
        if executable {
            self.executable.insert(path.clone());
        }
        self.total += bytes.len();
        self.files.insert(path, bytes);
        Ok(())
    }

    pub fn scoped(self, path: &str) -> Result<Self, SourceError> {
        check_path(path, true)?;
        if path.is_empty() {
            return Ok(self);
        }
        let mut scoped = Self::default();
        let prefix = format!("{path}/");
        for (key, value) in self.files {
            if let Some(key) = key.strip_prefix(&prefix) {
                scoped.insert_regular(
                    key.to_owned(),
                    value,
                    self.executable.contains(&format!("{prefix}{key}")),
                )?;
            }
        }
        if scoped.files.is_empty() {
            Err(SourceError::NotFound)
        } else {
            Ok(scoped)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PackMetadata {
    pub candidate_id: String,
    pub name: String,
    pub description: String,
    pub path: String,
    pub revision: String,
    pub model_invocable: bool,
}

pub fn staged_requirements(raw: &str) -> Result<crate::preflight::Requirements, String> {
    let (mapping, _) =
        split_frontmatter(raw, false).map_err(|_| "Invalid staged SKILL.md frontmatter")?;
    crate::preflight::requirements_from_frontmatter(&serde_yaml::Value::Mapping(mapping))
        .map_err(|e| e.to_string())
}

/// Public names only; inline hook command bodies are deliberately not copied.
pub fn staged_inline_hooks(raw: &str) -> Result<Vec<String>, String> {
    let (fm, _) =
        split_frontmatter(raw, false).map_err(|_| "Invalid staged SKILL.md frontmatter")?;
    let Some(hooks) = fm.get("hooks").and_then(|hooks| hooks.as_mapping()) else {
        return Ok(Vec::new());
    };
    if hooks.len() > 64 {
        return Err("Too many inline hook declarations".into());
    }
    hooks
        .keys()
        .map(|key| {
            key.as_str()
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= 64
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                })
                .map(str::to_owned)
                .ok_or_else(|| "Invalid inline hook name".to_owned())
        })
        .collect()
}

/// Reparse the exact personalized bytes; never validate a different SKILL.md.
pub fn validate_staged_skill(raw: &str, name: &str) -> Result<(), SourceError> {
    if raw.len() as u64 > MAX_SKILL_BYTES {
        return Err(SourceError::LimitExceeded);
    }
    parse_skill(raw, name, Path::new(""), &CommandSource::GlobalRefact)
        .map(|_| ())
        .map_err(|_| SourceError::InvalidPack)
}

#[derive(Clone, Debug)]
pub struct ResolvedPack {
    pub metadata: PackMetadata,
    pub files: BTreeMap<String, Vec<u8>>,
    pub executable: std::collections::BTreeSet<String>,
    pub skill: ResolvedSkill,
}

/// Every caller, including consumers, resolves the current snapshot. A missing
/// ID is acceptable only for a single-pack source. Never pick the first pack.
pub fn select(
    packs: Vec<ResolvedPack>,
    candidate: Option<&str>,
) -> Result<ResolvedPack, SourceError> {
    match candidate {
        Some(id) => packs
            .into_iter()
            .find(|p| p.metadata.candidate_id == id)
            .ok_or(SourceError::StaleCandidate),
        None if packs.len() == 1 => Ok(packs.into_iter().next().unwrap()),
        None if packs.is_empty() => Err(SourceError::NotFound),
        None => Err(SourceError::Ambiguous),
    }
}

pub fn resolve_tree(
    tree: SourceTree,
    identity: &str,
    revision: Option<&str>,
) -> Result<Vec<ResolvedPack>, SourceError> {
    let directories: Vec<_> = tree
        .files
        .keys()
        .filter_map(|p| {
            if p == "SKILL.md" {
                Some("")
            } else {
                p.strip_suffix("/SKILL.md")
            }
        })
        .collect();
    if directories.len() > MAX_PACKS {
        return Err(SourceError::LimitExceeded);
    }
    let mut packs = Vec::new();
    for directory in &directories {
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let raw = &tree.files[&format!("{prefix}SKILL.md")];
        if raw.len() as u64 > MAX_SKILL_BYTES {
            continue;
        }
        let Ok(raw_content) = std::str::from_utf8(raw) else {
            continue;
        };
        let Ok((fm, _)) = split_frontmatter(raw_content, false) else {
            continue;
        };
        let Some(name) = fm.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if name.len() > 128 || check_path(name, false).is_err() {
            continue;
        }
        if directory
            .rsplit('/')
            .next()
            .is_some_and(|p| !p.is_empty() && p != name)
        {
            continue;
        }
        let Ok(full) = parse_skill(
            raw_content,
            name,
            Path::new(""),
            &CommandSource::GlobalRefact,
        ) else {
            continue;
        };
        let mut digest = Sha256::new();
        digest.update(b"refact-skill-pack-v2\0");
        let mut files = BTreeMap::new();
        let mut executable = std::collections::BTreeSet::new();
        for (full_path, bytes) in tree.files.range(prefix.clone()..) {
            let Some(path) = full_path.strip_prefix(&prefix) else {
                break;
            };
            // A nested pack has its own identity and companions.
            if directories.iter().any(|other| {
                *other != *directory
                    && other.strip_prefix(&prefix).is_some_and(|child| {
                        !child.is_empty()
                            && path
                                .strip_prefix(child)
                                .is_some_and(|rest| rest.starts_with('/'))
                    })
            }) {
                continue;
            }
            add(&mut digest, path.as_bytes());
            add(&mut digest, bytes);
            let is_executable = tree.is_executable(full_path);
            digest.update([u8::from(is_executable)]);
            if is_executable {
                executable.insert(path.to_owned());
            }
            files.insert(path.to_owned(), bytes.clone());
        }
        let content = format!("{:x}", digest.finalize());
        let revision = revision.unwrap_or(&content);
        let mut digest = Sha256::new();
        digest.update(b"refact-skill-pack-candidate-v1\0");
        for field in [identity, revision, directory, &content] {
            add(&mut digest, field.as_bytes());
        }
        packs.push(ResolvedPack {
            metadata: PackMetadata {
                candidate_id: format!("pack1_{:x}", digest.finalize()),
                name: name.into(),
                description: crate::search::display_text(&full.index.description, 512),
                path: directory.to_string(),
                revision: revision.into(),
                model_invocable: !full.index.disable_model_invocation,
            },
            files,
            executable,
            skill: ResolvedSkill {
                full,
                path: PathBuf::new(),
                raw_content: raw_content.into(),
            },
        });
    }
    if packs.is_empty() && !directories.is_empty() {
        return Err(SourceError::InvalidPack);
    }
    if packs.is_empty() {
        return Err(SourceError::NotFound);
    }
    Ok(packs)
}

fn add(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

/// Read bounded metadata under a caller-selected source directory.
pub async fn read_source_text(
    root: &Path,
    relative: &str,
    limit: u64,
) -> Result<String, SourceError> {
    check_path(relative, false)?;
    let root = dunce::canonicalize(root).map_err(|_| SourceError::NotFound)?;
    crate::file_io::read_utf8(&root, Path::new(relative), limit)
        .await
        .map_err(|err| match err {
            crate::file_io::ReadError::TooLarge => SourceError::LimitExceeded,
            crate::file_io::ReadError::Io(err) if err.kind() == std::io::ErrorKind::NotFound => {
                SourceError::NotFound
            }
            _ => SourceError::UnsafePath,
        })
}

/// Load a contained directory without following symlinks. Files are opened
/// relative to a pinned boundary with the same no-follow reader as discovery.
pub async fn directory_tree(boundary: &Path, relative: &str) -> Result<SourceTree, SourceError> {
    read_directory_tree(boundary, relative, false).await
}

/// Read an install baseline without silently omitting unsupported files.
pub async fn installed_tree(boundary: &Path, relative: &str) -> Result<SourceTree, SourceError> {
    read_directory_tree(boundary, relative, true).await
}

/// Read an engine-generated install receipt without following aliases or links.
pub async fn installed_receipt_bytes(
    boundary: &Path,
    relative: &str,
) -> Result<Option<Vec<u8>>, SourceError> {
    check_path(relative, true)?;
    let path = Path::new(relative).join(INSTALL_RECEIPT_FILE);
    match crate::file_io::read_regular(boundary, &path, 16_384).await {
        Ok((bytes, false)) => Ok(Some(bytes)),
        Err(crate::file_io::ReadError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        _ => Err(SourceError::UnsafePath),
    }
}

async fn read_directory_tree(
    boundary: &Path,
    relative: &str,
    strict: bool,
) -> Result<SourceTree, SourceError> {
    check_path(relative, true)?;
    let boundary = dunce::canonicalize(boundary).map_err(|_| SourceError::NotFound)?;
    let mut tree = SourceTree::default();
    let mut pending = vec![String::new()];
    let root = boundary.join(relative);
    let mut count = 0;
    while let Some(dir) = pending.pop() {
        let current = root.join(&dir);
        if dunce::canonicalize(&current).map_err(|_| SourceError::NotFound)? != current {
            return Err(SourceError::UnsafePath);
        }
        let mut entries = tokio::fs::read_dir(&current)
            .await
            .map_err(|_| SourceError::NotFound)?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|_| SourceError::Unavailable)?
        {
            count += 1;
            if count > MAX_TREE_ENTRIES {
                return Err(SourceError::LimitExceeded);
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| SourceError::UnsafePath)?;
            if name.eq_ignore_ascii_case(".git") {
                if strict {
                    return Err(SourceError::UnsafePath);
                }
                continue;
            }
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            check_path(&path, false)?;
            if path.eq_ignore_ascii_case(INSTALL_RECEIPT_FILE) {
                if path != INSTALL_RECEIPT_FILE
                    || !entry
                        .file_type()
                        .await
                        .map_err(|_| SourceError::UnsafePath)?
                        .is_file()
                {
                    return Err(SourceError::UnsafePath);
                }
                continue; // Never use a local receipt as upstream authority.
            }
            let kind = entry
                .file_type()
                .await
                .map_err(|_| SourceError::Unavailable)?;
            if kind.is_dir() {
                if strict {
                    tree.installed_dirs.insert(path.clone());
                }
                pending.push(path);
            } else if kind.is_file() {
                let (bytes, executable) = crate::file_io::read_regular(
                    &boundary,
                    &Path::new(relative).join(&path),
                    (MAX_TREE_BYTES - tree.total) as u64,
                )
                .await
                .map_err(|err| match err {
                    crate::file_io::ReadError::TooLarge => SourceError::LimitExceeded,
                    _ => SourceError::UnsafePath,
                })?;
                tree.insert_regular(path, bytes, executable)?;
            } else {
                return Err(SourceError::UnsafePath);
            }
        }
    }
    Ok(tree)
}
