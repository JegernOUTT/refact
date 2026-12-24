//! Canonical, refresh-on-read resolution shared by discovery, tooling and activation.

use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::future::join_all;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::builtin::{self, BuiltinSkillIndex, BuiltinSkillKind};
use crate::file_io::{read_utf8, ReadError};
use crate::identity::{candidate_id, validate_skill_id, validate_skill_invocation_id, EDITOR_NAMESPACE};
use crate::metadata::{parse_skill, SkillFull, SkillIndex};
use crate::source::{ExtDirs, SkillRoot, SkillRoots};
use crate::CommandSource;

pub const MAX_SKILL_BYTES: u64 = 100 * 1024;
const MAX_INDEX_CANDIDATES_PER_ROOT: usize = 256;
const MAX_INDEX_ROOTS: usize = 64;
/// Every turn reads the folders an editor lends again, and nobody chose them for Refact. These
/// limits hold for all of them together.
const MAX_LENT_SKILLS: usize = 64;
const LENT_READ_TIME: Duration = Duration::from_secs(2);
/// How long a lent folder that was not read in time is left alone. Four times as long after each
/// further failure, up to the longest pause.
const FIRST_LENT_PAUSE: Duration = Duration::from_secs(5);
const LONGEST_LENT_PAUSE: Duration = Duration::from_secs(5 * 60);
/// The last pause of each folder that was not read completely since then.
static PAUSED: Mutex<BTreeMap<PathBuf, Pause>> = Mutex::new(BTreeMap::new());

struct Pause {
    until: Instant,
    length: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillErrorCode {
    InvalidId,
    MissingSkillFile,
    UnsafePath,
    NotRegularFile,
    TooLarge,
    NotUtf8,
    Unreadable,
    Frontmatter,
    InvalidField,
    NameMismatch,
    DuplicateRoot,
    TooSlow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillError {
    pub code: SkillErrorCode,
    pub message: String,
}

impl SkillError {
    pub(crate) fn new(code: SkillErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SkillCandidateStatus {
    Active,
    Invalid {
        #[serde(flatten)]
        reason: SkillError,
    },
    Shadowed {
        winner_path: PathBuf,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillCandidate {
    pub id: String,
    pub path: PathBuf,
    pub source: CommandSource,
    #[serde(flatten)]
    pub status: SkillCandidateStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRootDiagnostic {
    pub path: PathBuf,
    pub source: CommandSource,
    pub reason: SkillError,
}

#[derive(Clone, Debug)]
pub struct ResolvedSkill {
    pub full: SkillFull,
    pub path: PathBuf,
    /// Same bounded content that produced `full`; management must not reread unchecked paths.
    pub raw_content: String,
}

#[derive(Debug, Default)]
pub struct SkillResolution {
    pub winners: BTreeMap<String, ResolvedSkill>,
    /// Roots in precedence order, then candidates in lexical order within each root.
    pub candidates: Vec<SkillCandidate>,
    pub root_diagnostics: Vec<SkillRootDiagnostic>,
}

/// A candidate, with its content if it is usable.
type Found = (SkillCandidate, Option<ResolvedSkill>);

impl SkillResolution {
    fn add(&mut self, found: Vec<Found>) {
        for (candidate, skill) in found {
            if let Some(skill) = skill {
                self.winners.insert(candidate.id.clone(), skill);
            }
            self.candidates.push(candidate);
        }
    }

    pub fn indices(&self) -> Vec<SkillIndex> {
        self.winners
            .values()
            .map(|skill| skill.full.index.clone())
            .collect()
    }

    /// The local availability index, including shipped metadata and resolved disk winners.
    /// Built-in bodies are not parsed or added to `winners` by an index request.
    pub fn available_indices(&self) -> Vec<SkillIndex> {
        self.indices()
            .into_iter()
            .chain(builtin::index().iter().map(builtin_index))
            .collect()
    }
}

fn builtin_index(entry: &BuiltinSkillIndex) -> SkillIndex {
    SkillIndex {
        name: entry.id.to_owned(),
        description: entry.description.to_owned(),
        when_to_use: None,
        argument_hint: None,
        user_invocable: false,
        disable_model_invocation: !matches!(entry.kind, BuiltinSkillKind::Capability),
        source: CommandSource::BuiltinRefact,
    }
}

/// Validate a resolution query without loosening the grammar for disk or installed packs.
pub fn validate_available_skill_id(id: &str) -> Result<(), String> {
    if builtin::get(id).is_some() {
        Ok(())
    } else {
        validate_skill_invocation_id(id)
    }
}

#[derive(Clone, Copy)]
enum Wanted<'a> {
    All,
    Id(&'a str),
    /// In every namespace.
    Name(&'a str),
}

/// Resolve all roots afresh. Only a valid candidate may shadow a lower-precedence pack.
pub async fn resolve_skills(roots: &SkillRoots) -> SkillResolution {
    resolve(roots, Wanted::All).await
}

/// Resolve a single local identity, preserving invalid and shadowed candidates.
pub async fn resolve_skill_candidates(roots: &SkillRoots, id: &str) -> SkillResolution {
    if validate_skill_invocation_id(id).is_err() {
        return SkillResolution::default();
    }
    resolve(roots, Wanted::Id(id)).await
}

/// Resolve every identity a name without a namespace can stand for.
pub async fn resolve_skill_name(roots: &SkillRoots, name: &str) -> SkillResolution {
    if validate_skill_id(name).is_err() {
        return SkillResolution::default();
    }
    resolve(roots, Wanted::Name(name)).await
}

/// Resolve one invocation ID using the same precedence and checks as the complete index.
pub async fn resolve_skill(roots: &SkillRoots, id: &str) -> Option<ResolvedSkill> {
    if let Some(entry) = builtin::get(id) {
        let raw_content = builtin::load_pack(id)?;
        let mut full = parse_skill(
            raw_content,
            entry.slug,
            Path::new(""),
            &CommandSource::BuiltinRefact,
        )
        .ok()?;
        full.index = builtin_index(entry);
        return Some(ResolvedSkill {
            full,
            path: PathBuf::new(), // Embedded packs have no filesystem path.
            raw_content: raw_content.to_owned(),
        });
    }
    resolve_skill_candidates(roots, id).await.winners.remove(id)
}

async fn resolve(roots: &SkillRoots, wanted: Wanted<'_>) -> SkillResolution {
    let mut result = SkillResolution::default();
    let mut unique = Vec::new();
    let mut seen: HashMap<PathBuf, PathBuf> = HashMap::new();
    let (lent, roots): (Vec<_>, Vec<_>) = roots
        .0
        .iter()
        .partition(|root| matches!(root.source, CommandSource::LentByEditor(_)));
    // Retain the last occurrence of a physical root; aliases do not become collisions.
    for (i, root) in roots.into_iter().rev().enumerate() {
        if matches!(root.source, CommandSource::BuiltinRefact) {
            continue; // Filesystem roots cannot claim embedded provenance.
        }
        if matches!(wanted, Wanted::All) && i == MAX_INDEX_ROOTS {
            result.root_diagnostics.push(root_diagnostic(
                root,
                SkillError::new(SkillErrorCode::TooLarge, "Skill index root limit reached"),
            ));
            break;
        }
        match canonical_root(root).await {
            Ok(Some(path)) => {
                if let Some(winner) = seen.get(&path) {
                    result
                        .root_diagnostics
                        .push(root_diagnostic(root, duplicate_root(winner)));
                } else {
                    seen.insert(path.clone(), root.path.clone());
                    unique.push((root, path));
                }
            }
            Ok(None) => (),
            Err(reason) => result.root_diagnostics.push(root_diagnostic(root, reason)),
        }
    }
    result.root_diagnostics.reverse();
    // First, so that every other skill wins over a lent one.
    resolve_lent(&lent, wanted, seen, &mut result).await;
    for (root, path) in unique.into_iter().rev() {
        match read_root(&path, &root.source, wanted, MAX_INDEX_CANDIDATES_PER_ROOT).await {
            Ok(found) => result.add(found),
            Err(reason) => result.root_diagnostics.push(root_diagnostic(root, reason)),
        }
    }
    for candidate in &mut result.candidates {
        if matches!(candidate.status, SkillCandidateStatus::Active) {
            if let Some(winner) = result.winners.get(&candidate.id) {
                if winner.path != candidate.path {
                    candidate.status = SkillCandidateStatus::Shadowed {
                        winner_path: winner.path.clone(),
                    };
                }
            }
        }
    }
    result
}

/// A turn waits `LENT_READ_TIME` at most, and for a paused folder not at all.
async fn resolve_lent(
    roots: &[&SkillRoot],
    wanted: Wanted<'_>,
    mut seen: HashMap<PathBuf, PathBuf>,
    result: &mut SkillResolution,
) {
    if let Wanted::Id(id) = wanted {
        if id
            .split_once(':')
            .is_none_or(|(namespace, _)| namespace != EDITOR_NAMESPACE)
        {
            return;
        }
    }
    let deadline = Instant::now() + LENT_READ_TIME;
    // All at once, so that a folder that does not answer holds up no other.
    let reading = roots
        .iter()
        .map(|root| read_lent_root(root, wanted, &seen, deadline));
    let read = join_all(reading).await;
    for (root, read) in roots.iter().zip(read) {
        let found = read.and_then(|read| {
            let Some((path, mut found)) = read else {
                return Ok(Vec::new());
            };
            if let Some(winner) = seen.get(&path) {
                return Err(duplicate_root(winner));
            }
            seen.insert(path, root.path.clone());
            // The same skill in two layouts is not a collision.
            found.retain(|(candidate, skill)| {
                let other = result.winners.get(&candidate.id);
                skill
                    .as_ref()
                    .zip(other)
                    .is_none_or(|(skill, other)| skill.raw_content != other.raw_content)
            });
            if result.candidates.len() + found.len() > MAX_LENT_SKILLS {
                return Err(too_many_skills());
            }
            Ok(found)
        });
        match found {
            Ok(found) => result.add(found),
            Err(reason) => result.root_diagnostics.push(root_diagnostic(root, reason)),
        }
    }
}

/// The canonical path with its candidates, or nothing if the root does not exist.
async fn read_lent_root(
    root: &SkillRoot,
    wanted: Wanted<'_>,
    own_roots: &HashMap<PathBuf, PathBuf>,
    deadline: Instant,
) -> Result<Option<(PathBuf, Vec<Found>)>, SkillError> {
    let started = Instant::now();
    let reading = async {
        #[cfg(any(test, feature = "test-support"))]
        crate::test_support::answer(&root.path).await;
        let Some(path) = canonical_root(root).await? else {
            return Ok(None);
        };
        if let Some(winner) = own_roots.get(&path) {
            return Err(duplicate_root(winner));
        }
        let found = read_root(&path, &root.source, wanted, MAX_LENT_SKILLS).await?;
        Ok(Some((path, found)))
    };
    if !is_paused(&root.path) {
        if let Ok(read) = tokio::time::timeout_at(deadline, reading).await {
            // A single skill takes a fraction of the time, so it does not show that all is well.
            if matches!(wanted, Wanted::All) {
                paused().remove(&root.path);
            }
            return read;
        }
        pause(&root.path, started);
    }
    Err(SkillError::new(
        SkillErrorCode::TooSlow,
        "The editor's folder was not read in time and is left out for now",
    ))
}

fn paused() -> MutexGuard<'static, BTreeMap<PathBuf, Pause>> {
    PAUSED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_paused(root: &Path) -> bool {
    let paused = paused();
    paused
        .get(root)
        .is_some_and(|pause| Instant::now() < pause.until)
}

fn pause(root: &Path, started: Instant) {
    let mut paused = paused();
    paused.retain(|_, pause| started < pause.until + LONGEST_LENT_PAUSE);
    let length = match paused.get(root) {
        // Another reader met the same failure.
        Some(pause) if started < pause.until => return,
        Some(pause) => (pause.length * 4).min(LONGEST_LENT_PAUSE),
        None => FIRST_LENT_PAUSE,
    };
    let until = Instant::now() + length;
    paused.insert(
        root.to_path_buf(),
        Pause {
            until,
            length,
        },
    );
}

/// The candidates below one canonical root.
async fn read_root(
    root: &Path,
    source: &CommandSource,
    wanted: Wanted<'_>,
    limit: usize,
) -> Result<Vec<Found>, SkillError> {
    let mut found = Vec::new();
    for (id, dir) in scan(root, source, wanted, limit).await? {
        let (path, status, skill) = match load_candidate(root, &dir, source).await {
            Ok(skill) => (
                skill.path.clone(),
                SkillCandidateStatus::Active,
                Some(skill),
            ),
            Err(reason) => (
                dir.join("SKILL.md"),
                SkillCandidateStatus::Invalid {
                    reason,
                },
                None,
            ),
        };
        let candidate = SkillCandidate {
            id,
            path,
            status,
            source: source.clone(),
        };
        found.push((candidate, skill));
    }
    Ok(found)
}

fn too_many_skills() -> SkillError {
    SkillError::new(
        SkillErrorCode::TooLarge,
        "Too many skill candidates to index this root; activate by ID or split the root",
    )
}

fn duplicate_root(winner: &Path) -> SkillError {
    SkillError::new(
        SkillErrorCode::DuplicateRoot,
        format!("Same directory as higher-precedence root {winner:?}"),
    )
}

fn root_diagnostic(root: &SkillRoot, reason: SkillError) -> SkillRootDiagnostic {
    SkillRootDiagnostic {
        path: root.path.clone(),
        source: root.source.clone(),
        reason,
    }
}

async fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    tokio::fs::canonicalize(path)
        .await
        .map(|p| dunce::simplified(&p).to_path_buf())
}

async fn canonical_root(root: &SkillRoot) -> Result<Option<PathBuf>, SkillError> {
    let path = match canonical(&root.path).await {
        Ok(path) => path,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unreadable("skill root", err)),
    };
    let boundary = canonical(&root.boundary)
        .await
        .map_err(|err| unreadable("skill root boundary", err))?;
    if !path.starts_with(boundary) {
        return Err(SkillError::new(
            SkillErrorCode::UnsafePath,
            "Skill root resolves outside its configured boundary",
        ));
    }
    Ok(Some(path))
}

async fn scan(
    root: &Path,
    source: &CommandSource,
    wanted: Wanted<'_>,
    limit: usize,
) -> Result<Vec<(String, PathBuf)>, SkillError> {
    let name = match wanted {
        Wanted::All => None,
        Wanted::Id(id) => {
            let name = id.rsplit(':').next().unwrap_or(id);
            if candidate_id(source, name) != id {
                return Ok(vec![]);
            }
            Some(name)
        }
        Wanted::Name(name) => Some(name),
    };
    if let Some(name) = name {
        let path = root.join(name);
        return match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) if meta.is_dir() || meta.file_type().is_symlink() => {
                Ok(vec![(candidate_id(source, name), path)])
            }
            Ok(_) => Ok(vec![]),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(vec![]),
            Err(err) => Err(unreadable("skill candidate", err)),
        };
    }
    let mut dirs = Vec::new();
    let mut entries = tokio::fs::read_dir(root)
        .await
        .map_err(|err| unreadable("skill root", err))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|err| unreadable("skill root entry", err))?
    {
        let dir_name = entry.file_name();
        if dir_name.to_string_lossy().starts_with('.') {
            continue;
        }
        let id = candidate_id(source, &dir_name.to_string_lossy());
        // Report symlink candidates as invalid without following them.
        if let Ok(kind) = entry.file_type().await {
            if kind.is_dir() || kind.is_symlink() {
                if dirs.len() == limit {
                    return Err(too_many_skills());
                }
                dirs.push((id, entry.path()));
            }
        }
    }
    dirs.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(dirs)
}

async fn load_candidate(
    root: &Path,
    dir: &Path,
    source: &CommandSource,
) -> Result<ResolvedSkill, SkillError> {
    let dir_name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            SkillError::new(
                SkillErrorCode::InvalidId,
                "Skill directory name must be valid UTF-8",
            )
        })?;
    let dir_meta = tokio::fs::symlink_metadata(dir)
        .await
        .map_err(|err| unreadable("skill directory", err))?;
    if !dir_meta.is_dir()
        || canonical(dir)
            .await
            .map_err(|err| unreadable("skill directory", err))?
            != dir
    {
        return Err(SkillError::new(
            SkillErrorCode::UnsafePath,
            "Use a real directory, not a symlink or redirect, for the skill pack",
        ));
    }
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .map_err(|err| unreadable("skill directory", err))?;
    let path = loop {
        let entry = entries
            .next_entry()
            .await
            .map_err(|err| unreadable("skill directory entry", err))?
            .ok_or_else(|| {
                SkillError::new(
                    SkillErrorCode::MissingSkillFile,
                    "Add a case-sensitive `SKILL.md` file to the pack",
                )
            })?;
        if entry.file_name() != "SKILL.md" {
            continue;
        }
        let kind = entry
            .file_type()
            .await
            .map_err(|err| unreadable("SKILL.md", err))?;
        if kind.is_symlink() {
            return Err(SkillError::new(
                SkillErrorCode::UnsafePath,
                "SKILL.md must not be a symlink",
            ));
        }
        if !kind.is_file() {
            return Err(SkillError::new(
                SkillErrorCode::NotRegularFile,
                "SKILL.md must be a regular file",
            ));
        }
        break entry.path();
    };
    let raw_content = read_utf8(root, &Path::new(dir_name).join("SKILL.md"), MAX_SKILL_BYTES)
        .await
        .map_err(|err| match err {
            ReadError::Io(err) => unreadable("SKILL.md", err),
            ReadError::NotRegular => SkillError::new(
                SkillErrorCode::NotRegularFile,
                "SKILL.md must be a regular file",
            ),
            ReadError::TooLarge => SkillError::new(
                SkillErrorCode::TooLarge,
                "Shorten SKILL.md to at most 100 KiB; move details into companion files",
            ),
            ReadError::NotUtf8 => {
                SkillError::new(SkillErrorCode::NotUtf8, "Save SKILL.md as UTF-8")
            }
        })?;
    let full = parse_skill(&raw_content, dir_name, dir, source)?;
    Ok(ResolvedSkill {
        full,
        path,
        raw_content,
    })
}

fn unreadable(subject: &str, err: std::io::Error) -> SkillError {
    SkillError::new(
        SkillErrorCode::Unreadable,
        format!("Could not read {subject}: {err}"),
    )
}

pub async fn load_skill_indices(ext_dirs: &ExtDirs) -> Vec<SkillIndex> {
    resolve_skills(&ext_dirs.into()).await.indices()
}

pub async fn load_skill_full(ext_dirs: &ExtDirs, name: &str) -> Option<SkillFull> {
    resolve_skill(&ext_dirs.into(), name)
        .await
        .map(|skill| skill.full)
}

#[cfg(test)]
mod lent_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// `load_candidate` takes the canonical directory discovery resolves, so tests that call it
    /// directly need a canonical temp dir (macOS spells it through /var -> /private/var).
    fn canonical_tempdir() -> tempfile::TempDir {
        tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn test_load_skill_valid() {
        let tmp = canonical_tempdir();
        let skill_dir = tmp.path().join("skills").join("my_skill");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();

        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: my_skill\ndescription: A useful skill\nargument-hint: \"<arg>\"\nallowed-tools:\n  - search\nmodel: gpt-4o\ncontext: fork\nuser-invocable: true\n---\nDo something useful with $ARGUMENTS",
        )
        .await
        .unwrap();

        let source = CommandSource::GlobalRefact;
        let result = load_candidate(skill_dir.parent().unwrap(), &skill_dir, &source).await;
        assert!(result.is_ok());
        let full = result.unwrap().full;
        assert_eq!(full.index.name, "my_skill");
        assert_eq!(full.index.description, "A useful skill");
        assert!(full.index.user_invocable);
        assert_eq!(full.argument_hint, "<arg>");
        assert_eq!(full.allowed_tools, vec!["search"]);
        assert_eq!(full.model, Some("gpt-4o".to_string()));
        assert_eq!(full.context, Some("fork".to_string()));
        assert_eq!(full.body, "Do something useful with $ARGUMENTS");
    }

    #[tokio::test]
    async fn test_load_skill_defaults() {
        let tmp = canonical_tempdir();
        let skill_dir = tmp.path().join("skills").join("minimal");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();

        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: minimal\ndescription: Minimal skill\n---\nBody",
        )
        .await
        .unwrap();

        let full = load_candidate(
            skill_dir.parent().unwrap(),
            &skill_dir,
            &CommandSource::GlobalRefact,
        )
        .await
        .unwrap()
        .full;
        assert!(full.index.user_invocable);
        assert!(full.model.is_none());
        assert!(full.context.is_none());
        assert!(full.agent.is_none());
        assert!(full.allowed_tools.is_empty());
    }

    #[tokio::test]
    async fn test_load_skill_indices_precedence() {
        let global_tmp = tempfile::tempdir().unwrap();
        let project_tmp = tempfile::tempdir().unwrap();

        for (root, desc) in &[
            (global_tmp.path(), "Global version"),
            (project_tmp.path(), "Project version"),
        ] {
            let dir = root.join("skills").join("shared_skill");
            tokio::fs::create_dir_all(&dir).await.unwrap();
            tokio::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: shared_skill\ndescription: {}\n---\nBody", desc),
            )
            .await
            .unwrap();
        }

        let ext_dirs = ExtDirs {
            global_dirs: vec![global_tmp.path().to_path_buf()],
            installed_dirs: vec![],
            project_dirs: vec![project_tmp.path().to_path_buf()],
        };
        let indices = load_skill_indices(&ext_dirs).await;
        assert_eq!(indices.len(), 1);
        assert_eq!(indices[0].description, "Project version");
    }

    #[tokio::test]
    async fn test_load_skill_full_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills").join("finder");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();
        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: finder\ndescription: Find stuff\n---\nSearch for $ARGUMENTS",
        )
        .await
        .unwrap();

        let ext_dirs = ExtDirs {
            global_dirs: vec![tmp.path().to_path_buf()],
            installed_dirs: vec![],
            project_dirs: vec![],
        };
        let full = load_skill_full(&ext_dirs, "finder").await;
        assert!(full.is_some());
        assert_eq!(full.unwrap().index.name, "finder");
    }

    #[tokio::test]
    async fn test_skill_body_under_limit() {
        let tmp = canonical_tempdir();
        let skill_dir = tmp.path().join("skills").join("large_skill");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();

        let body = "x".repeat(50 * 1024);
        let content = format!(
            "---\nname: large_skill\ndescription: Large body skill\n---\n{}",
            body
        );
        tokio::fs::write(skill_dir.join("SKILL.md"), &content)
            .await
            .unwrap();

        let index = load_candidate(
            skill_dir.parent().unwrap(),
            &skill_dir,
            &CommandSource::GlobalRefact,
        )
        .await;
        let index = index.unwrap().full.index;
        assert_eq!(index.name, "large_skill");
        assert_eq!(index.description, "Large body skill");
        assert!(index.user_invocable);
    }

    #[tokio::test]
    async fn test_load_skill_name_dir_mismatch_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("skills").join("foo");
        tokio::fs::create_dir_all(&skill_dir).await.unwrap();
        tokio::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: bar\ndescription: Mismatched name\n---\nBody",
        )
        .await
        .unwrap();

        let source = CommandSource::GlobalRefact;
        let result = load_candidate(skill_dir.parent().unwrap(), &skill_dir, &source).await;
        assert!(result.is_err(), "name/dir mismatch should be rejected");

        let ext_dirs = ExtDirs {
            global_dirs: vec![tmp.path().to_path_buf()],
            installed_dirs: vec![],
            project_dirs: vec![],
        };
        let indices = load_skill_indices(&ext_dirs).await;
        assert!(
            indices.is_empty(),
            "mismatched skill should not appear in indices"
        );
    }
}
