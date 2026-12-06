//! Pure review of one already-read candidate snapshot and, for updates, its installed baseline.
//!
//! The caller owns source resolution, file I/O, path containment, and binding the exact staged
//! artifacts to any later operation. Pass complete sets of regular files as immutable views;
//! never omit an unclassified file or substitute a preview for its contents. The report is
//! neither verification of provenance nor an approval, activation, or execution decision.
//!
//! Inventory classification is descriptive, not an exhaustive analysis of executable behavior.
//! It recognizes root `tools.json`, hook files (`HOOK.md`, `hooks.json`, and `hooks/`), and
//! likely scripts (conventional directory/extension, executable bit, shebang, or declared
//! tool entrypoint). An unlisted file is still part of the exact snapshot identity.

use std::{collections::BTreeMap, error::Error, fmt};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{preflight, tool_manifest::SkillToolManifest};

pub const TOOL_MANIFEST_PATH: &str = "tools.json";
pub const MAX_FILES: usize = 256;
pub const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 240;
pub const MAX_PREVIEW_BYTES: usize = 4096;
pub const MAX_PREVIEW_LINES: usize = 80;
pub const MAX_PREREQUISITE_NAMES: usize = 64;
const MAX_NAME_BYTES: usize = 64;
const MAX_LABEL_BYTES: usize = 160;

/// One regular file from the trusted stage or installed baseline. The path is a logical,
/// skill-relative label, not a source locator or a path to open. Labels use slash separators
/// and ASCII letters, digits, dots, underscores, and hyphens. No case-folding or path
/// normalization is done. The caller handles filesystem-specific conflicts and containment.
/// Special files, symlinks, and install-affecting metadata other than the executable bit are
/// outside this model.
pub struct StagedFile<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
    pub executable: bool,
    /// Optional display-safe text derived from these same staged bytes. Do not provide raw
    /// unreviewed source/config or substitute live host data. When in doubt omit the preview;
    /// bounding text is not secret detection. Ignored on installed baseline descriptors.
    pub preview: Option<PreviewExcerpt<'a>>,
}

pub struct PreviewExcerpt<'a> {
    pub text: &'a str,
    /// True if the caller already supplied an excerpt rather than the full display-safe text.
    pub truncated: bool,
}

/// Public display identifiers only, not filesystem paths, raw URLs, or transport metadata.
/// For example: source `GitHub example-org example-skill`, revision `v1.2.3`, or source
/// `Local file` with no revision. The caller must derive them from the same trusted stage.
pub struct Provenance<'a> {
    pub source: &'a str,
    pub revision: Option<&'a str>,
}

/// A third-party assertion, not verification. Displayed only for an exact digest match.
/// The issuer and label are public display identifiers, not URLs or private metadata.
pub struct AuditClaim<'a> {
    pub digest: &'a str,
    pub issuer: &'a str,
    pub label: &'a str,
}

pub struct ReviewInput<'a> {
    /// Public skill name, not a path.
    pub name: &'a str,
    pub provenance: Provenance<'a>,
    pub files: &'a [StagedFile<'a>],
    /// `None` is an install; `Some` (even if empty) is an update against the actual installed
    /// file set the caller read. Never represent an unread/unknown baseline as empty.
    pub installed: Option<&'a [StagedFile<'a>]>,
    /// Structured declarations read from the staged skill. Propagate a frontmatter adapter
    /// error rather than treating it as an empty requirement set.
    pub requirements: &'a preflight::Requirements,
    pub observations: &'a preflight::Observations,
    pub audit: Option<AuditClaim<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewReport {
    pub name: String,
    pub provenance: ReviewProvenance,
    pub digest: String,
    /// Map each check to one UI row using its kind and declared names as the display name,
    /// and pass its status through. Grouped alternatives are a single check, not all required.
    pub prerequisites: preflight::Report,
    pub inventory: ReviewInventory,
    pub change: ReviewChange,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit: Option<AuditEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewProvenance {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditEvidence {
    pub issuer: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReviewInventory {
    pub scripts: Vec<ReviewFile>,
    pub hooks: Vec<ReviewFile>,
    pub manifests: Vec<ReviewFile>,
    pub tools: Vec<ReviewTool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewFile {
    pub path: String,
    pub executable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<ReviewPreview>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewTool {
    pub id: String,
    pub entrypoint: String,
    pub entrypoint_present: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewPreview {
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ReviewChange {
    Install,
    Update {
        /// True when any existing file will be overwritten or removed.
        destructive: bool,
        added_files: Vec<String>,
        changed_files: Vec<String>,
        removed_files: Vec<String>,
    },
}

/// Errors deliberately carry no rejected source strings or file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewError {
    TooManyFiles,
    TooManyBytes,
    InvalidRelativePath,
    DuplicatePath,
    InvalidDisplayLabel,
    TooManyPrerequisites,
    InvalidPrerequisiteName,
}

impl fmt::Display for ReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooManyFiles => "too many files in skill snapshot",
            Self::TooManyBytes => "skill snapshot exceeds byte limit",
            Self::InvalidRelativePath => "invalid skill-relative file label",
            Self::DuplicatePath => "duplicate skill-relative file label",
            Self::InvalidDisplayLabel => "invalid public skill or provenance label",
            Self::TooManyPrerequisites => "too many declared prerequisite names",
            Self::InvalidPrerequisiteName => "invalid prerequisite identifier",
        })
    }
}

impl Error for ReviewError {}

pub fn build_report(input: ReviewInput<'_>) -> Result<ReviewReport, ReviewError> {
    let Provenance {
        source,
        revision,
    } = input.provenance;
    if !display_label(input.name) || !display_label(source) || !revision.is_none_or(identifier) {
        return Err(ReviewError::InvalidDisplayLabel);
    }
    let files = index_files(input.files)?;
    let installed = input.installed.map(index_files).transpose()?;
    let prerequisites = evaluate(input.requirements, input.observations)?;
    let digest = digest_files(&files);
    let audit = input
        .audit
        .filter(|claim| {
            claim.digest == digest && display_label(claim.issuer) && display_label(claim.label)
        })
        .map(|claim| AuditEvidence {
            issuer: claim.issuer.to_owned(),
            label: claim.label.to_owned(),
        });
    Ok(ReviewReport {
        name: input.name.to_owned(),
        provenance: ReviewProvenance {
            source: source.to_owned(),
            revision: revision.map(str::to_owned),
        },
        inventory: inventory(&files),
        change: change(&files, installed.as_ref()),
        digest,
        prerequisites,
        audit,
    })
}

/// Full `sha256:<lowercase hex>` content identity, identical to the report's digest.
///
/// V1 hashes `refact-staged-skill\0v1\0`, a u64 BE file count, then files sorted by exact
/// label bytes. Each file is encoded as a u64 BE path length, path bytes, a 0/1 executable
/// byte, a u64 BE content length, and all content bytes. No text/line ending normalization.
/// This identifies the file snapshot, not the source, stage transaction, baseline, or policy
/// context. Bind any required operation context separately. Display metadata, observations,
/// excerpts, and audit claims never affect content identity.
pub fn snapshot_digest(files: &[StagedFile<'_>]) -> Result<String, ReviewError> {
    Ok(digest_files(&index_files(files)?))
}

type Files<'a> = BTreeMap<&'a str, &'a StagedFile<'a>>;

fn index_files<'a>(files: &'a [StagedFile<'a>]) -> Result<Files<'a>, ReviewError> {
    if files.len() > MAX_FILES {
        return Err(ReviewError::TooManyFiles);
    }
    let mut remaining_bytes = MAX_SNAPSHOT_BYTES;
    let mut index = BTreeMap::new();
    for file in files {
        if !relative_label(file.path) {
            return Err(ReviewError::InvalidRelativePath);
        }
        remaining_bytes = remaining_bytes
            .checked_sub(file.bytes.len())
            .ok_or(ReviewError::TooManyBytes)?;
        if index.insert(file.path, file).is_some() {
            return Err(ReviewError::DuplicatePath);
        }
    }
    Ok(index)
}

fn relative_label(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.ends_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

fn display_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= MAX_LABEL_BYTES
        && label.trim() == label
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-+()".contains(&b))
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}

fn digest_files(files: &Files<'_>) -> String {
    let mut hash = Sha256::new();
    hash.update(b"refact-staged-skill\0v1\0");
    hash.update((files.len() as u64).to_be_bytes());
    for (path, file) in files {
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path.as_bytes());
        hash.update([u8::from(file.executable)]);
        hash.update((file.bytes.len() as u64).to_be_bytes());
        hash.update(file.bytes);
    }
    format!("sha256:{:x}", hash.finalize())
}

fn evaluate(
    requirements: &preflight::Requirements,
    observations: &preflight::Observations,
) -> Result<preflight::Report, ReviewError> {
    let lists = [
        &requirements.platforms,
        &requirements.all_binaries,
        &requirements.any_binaries,
        &requirements.runtimes,
    ];
    let mut remaining = MAX_PREREQUISITE_NAMES;
    for count in lists
        .iter()
        .map(|list| list.len())
        .chain([requirements.environment.len()])
    {
        remaining = remaining
            .checked_sub(count)
            .ok_or(ReviewError::TooManyPrerequisites)?;
    }
    if !lists.into_iter().flatten().all(|name| identifier(name))
        || !requirements
            .environment
            .iter()
            .all(|name| name.as_str().len() <= MAX_NAME_BYTES)
    {
        return Err(ReviewError::InvalidPrerequisiteName);
    }
    // Compatibility prose is not a check and can contain arbitrary host details. Do not
    // copy it, even temporarily. Observations supply only names and presence states.
    let structured = preflight::Requirements {
        platforms: requirements.platforms.clone(),
        all_binaries: requirements.all_binaries.clone(),
        any_binaries: requirements.any_binaries.clone(),
        runtimes: requirements.runtimes.clone(),
        environment: requirements.environment.clone(),
        compatibility: None,
    };
    Ok(preflight::evaluate(&structured, observations))
}

fn inventory(files: &Files<'_>) -> ReviewInventory {
    let manifest = files
        .get(TOOL_MANIFEST_PATH)
        .and_then(|file| SkillToolManifest::parse(file.bytes).ok());
    let mut inventory = ReviewInventory::default();
    if let Some(manifest) = &manifest {
        inventory.tools = manifest
            .inventory()
            .iter()
            .map(|tool| ReviewTool {
                id: tool.id.to_string(),
                entrypoint: tool.entrypoint.clone(),
                entrypoint_present: files.contains_key(tool.entrypoint.as_str()),
            })
            .collect();
    }
    for (&path, file) in files {
        let group = if path == TOOL_MANIFEST_PATH {
            // Show the staged manifest even if invalid. Do not echo parser diagnostics.
            &mut inventory.manifests
        } else if matches!(path, "HOOK.md" | "hooks.json") || path.starts_with("hooks/") {
            &mut inventory.hooks
        } else if path.starts_with("scripts/")
            || file.executable
            || file.bytes.starts_with(b"#!")
            || script_extension(path)
            || manifest
                .as_ref()
                .is_some_and(|m| m.inventory().iter().any(|tool| tool.entrypoint == path))
        {
            &mut inventory.scripts
        } else {
            continue;
        };
        group.push(ReviewFile {
            path: path.to_owned(),
            executable: file.executable,
            preview: file.preview.as_ref().and_then(bounded_preview),
        });
    }
    inventory
}

pub fn might_be_executable(path: &str, bytes: &[u8], executable: bool) -> bool {
    path == TOOL_MANIFEST_PATH
        || matches!(path, "HOOK.md" | "hooks.json")
        || path.starts_with("hooks/")
        || path.starts_with("scripts/")
        || executable
        || bytes.starts_with(b"#!")
        || script_extension(path)
}

fn script_extension(path: &str) -> bool {
    let extension = path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension);
    extension.is_some_and(|extension| {
        [
            "sh", "bash", "zsh", "fish", "py", "js", "mjs", "cjs", "ts", "mts", "cts", "rb", "pl",
            "ps1", "bat", "cmd", "lua",
        ]
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    })
}

fn bounded_preview(excerpt: &PreviewExcerpt<'_>) -> Option<ReviewPreview> {
    let text = excerpt.text;
    let mut end = text.len().min(MAX_PREVIEW_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if text.as_bytes().get(end) == Some(&b'\n') && text[..end].ends_with('\r') {
        end -= 1; // Keep CRLF intact at the byte cutoff.
    }
    let mut lines = 1;
    let mut chars = text[..end].char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        match c {
            '\r' | '\n' => {
                if c == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
                    chars.next();
                }
                let after_break = chars.peek().map_or(end, |&(index, _)| index);
                if lines == MAX_PREVIEW_LINES && after_break < text.len() {
                    end = index;
                    break;
                }
                lines += 1;
            }
            c if c.is_control() && c != '\t' => return None,
            _ => {}
        }
    }
    Some(ReviewPreview {
        text: text[..end].to_owned(),
        truncated: excerpt.truncated || end < text.len(),
    })
}

fn change(files: &Files<'_>, installed: Option<&Files<'_>>) -> ReviewChange {
    let Some(installed) = installed else {
        return ReviewChange::Install;
    };
    let mut added_files = Vec::new();
    let mut changed_files = Vec::new();
    for (&path, file) in files {
        match installed.get(path) {
            None => added_files.push(path.to_owned()),
            Some(old) if old.executable != file.executable || old.bytes != file.bytes => {
                changed_files.push(path.to_owned());
            }
            Some(_) => {}
        }
    }
    let removed_files: Vec<_> = installed
        .keys()
        .filter(|path| !files.contains_key(**path))
        .map(|path| (*path).to_owned())
        .collect();
    ReviewChange::Update {
        destructive: !changed_files.is_empty() || !removed_files.is_empty(),
        added_files,
        changed_files,
        removed_files,
    }
}
