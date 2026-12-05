use std::fmt;

use serde::{Deserialize, Serialize};

use crate::catalog::{exact_semver, safe_segment};
use crate::validate_skill_id;

pub const INSTALLED_SKILL_SCHEMA_VERSION: u32 = 1;

/// Scope relative to the installation's enclosing config root. Local records
/// belong to one checkout, not to a shared database of projects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallScope {
    Global,
    Local,
}

/// The install slot, independent of the package's upstream identity or display name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledSkillId {
    scope: InstallScope,
    #[serde(deserialize_with = "deserialize_install_name")]
    name: String,
}

impl InstalledSkillId {
    pub fn new(scope: InstallScope, name: impl Into<String>) -> Result<Self, ProvenanceError> {
        let name = name.into();
        check_install_name(&name)?;
        Ok(Self {
            scope,
            name,
        })
    }

    pub fn scope(&self) -> InstallScope {
        self.scope
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

fn workspace_root(root: &str) -> bool {
    std::path::Path::new(root).is_absolute()
        && root.len() <= 4096
        && !root.chars().any(char::is_control)
}

fn check_install_name(name: &str) -> Result<(), ProvenanceError> {
    if !crate::identity::portable_component(name) || validate_skill_id(name).is_err() {
        return Err(ProvenanceError::InvalidInstallName);
    }
    Ok(())
}

fn deserialize_install_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let name = String::deserialize(d)?;
    check_install_name(&name).map_err(serde::de::Error::custom)?;
    Ok(name)
}

/// SHA-256 in lowercase hex on the wire. For `tree_digest`, the hashed format is
/// the schema-v1 pack tree defined in `install_plan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl TryFrom<String> for Sha256Digest {
    type Error = ProvenanceError;

    fn try_from(hex: String) -> Result<Self, Self::Error> {
        if !lower_hex(&hex, 64) {
            return Err(ProvenanceError::InvalidDigest);
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16)
                .map_err(|_| ProvenanceError::InvalidDigest)?;
        }
        Ok(Self(bytes))
    }
}

impl From<Sha256Digest> for String {
    fn from(digest: Sha256Digest) -> Self {
        digest.to_string()
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Structured public locator. The adapter supplies canonical identifiers, not
/// the user-supplied command line, URLs, catalog display rows or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RequestedSelector {
    #[serde(rename = "github")]
    GitHub {
        owner: String,
        repo: String,
        /// Canonical repo-relative skill directory. `""` means the repo root.
        path: String,
        revision: GitHubRequest,
    },
    #[serde(rename = "clawhub")]
    ClawHub {
        owner: String,
        slug: String,
        version: PackageRequest,
    },
    Git {
        repository: String,
        path: String,
        reference: Option<String>,
        catalog_id: Option<String>,
    },
    Web {
        url: String,
        path: String,
        catalog_id: Option<String>,
    },
    Workspace {
        root: String,
        path: String,
    },
    Marketplace {
        source_id: String,
        item_id: Option<String>,
        path: String,
        canonical_reference: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_root: Option<String>,
    },
    Embedded {
        source_id: String,
        item_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum GitHubRequest {
    // Empty struct variants, not unit variants, so Serde rejects unknown fields.
    DefaultBranch {},
    Branch { name: String },
    Tag { name: String },
    Commit { oid: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PackageRequest {
    Latest {},
    Exact { version: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateTracking {
    Floating,
    Pinned,
}

impl RequestedSelector {
    pub fn tracking(&self) -> UpdateTracking {
        use UpdateTracking::*;
        match self {
            Self::GitHub {
                revision:
                    GitHubRequest::Tag {
                        ..
                    }
                    | GitHubRequest::Commit {
                        ..
                    },
                ..
            }
            | Self::ClawHub {
                version: PackageRequest::Exact {
                    ..
                },
                ..
            } => Pinned,
            Self::Git {
                reference: Some(reference),
                ..
            } if reference != "HEAD" && !reference.starts_with("refs/heads/") => Pinned,
            _ => Floating,
        }
    }

    pub fn validate(&self) -> Result<(), ProvenanceError> {
        let valid = match self {
            Self::GitHub {
                owner,
                repo,
                path,
                revision,
            } => {
                github_component(owner)
                    && github_component(repo)
                    && !repo.ends_with(".git")
                    && (path.is_empty()
                        || (path.len() <= 4096 && path.split('/').all(safe_segment)))
                    && match revision {
                        GitHubRequest::DefaultBranch {} => true,
                        GitHubRequest::Branch {
                            name,
                        }
                        | GitHubRequest::Tag {
                            name,
                        } => git_ref(name),
                        GitHubRequest::Commit {
                            oid,
                        } => lower_hex(oid, 40),
                    }
            }
            Self::ClawHub {
                owner,
                slug,
                version,
            } => {
                safe_segment(owner)
                    && safe_segment(slug)
                    && match version {
                        PackageRequest::Latest {} => true,
                        PackageRequest::Exact {
                            version,
                        } => valid_version(version),
                    }
            }
            Self::Embedded {
                source_id,
                item_id,
            } => safe_segment(source_id) && safe_segment(item_id),
            Self::Git {
                repository,
                path,
                reference,
                catalog_id,
            } => {
                public_url(repository)
                    && pack_path(path)
                    && reference
                        .as_deref()
                        .is_none_or(crate::pack_source::valid_ref)
                    && catalog_id.as_deref().is_none_or(safe_segment)
            }
            Self::Web {
                url,
                path,
                catalog_id,
            } => {
                public_url(url) && pack_path(path) && catalog_id.as_deref().is_none_or(safe_segment)
            }
            Self::Workspace {
                root,
                path,
            } => workspace_root(root) && pack_path(path),
            Self::Marketplace {
                source_id,
                item_id,
                path,
                canonical_reference,
                local_root,
            } => {
                safe_segment(source_id)
                    && item_id.as_deref().is_none_or(safe_segment)
                    && pack_path(path)
                    && canonical_reference.as_deref().is_none_or(public_url)
                    && local_root.as_deref().is_none_or(workspace_root)
                    && (canonical_reference.is_none() || local_root.is_none())
            }
        };
        if valid {
            Ok(())
        } else {
            Err(ProvenanceError::InvalidSelector)
        }
    }

    pub(crate) fn validate_resolution(
        &self,
        resolved: &ResolvedRevision,
    ) -> Result<(), ProvenanceError> {
        self.validate()?;
        let matches = match (self, resolved) {
            (
                Self::GitHub {
                    revision, ..
                },
                ResolvedRevision::GitHub {
                    commit,
                },
            ) => {
                lower_hex(commit, 40)
                    && !matches!(revision, GitHubRequest::Commit { oid } if oid != commit)
            }
            (
                Self::ClawHub {
                    version, ..
                },
                ResolvedRevision::ClawHub {
                    version: exact,
                },
            ) => {
                valid_version(exact)
                    && !matches!(version, PackageRequest::Exact { version } if version != exact)
            }
            (
                Self::Embedded {
                    ..
                },
                ResolvedRevision::Embedded {
                    ..
                },
            ) => true,
            (
                Self::Git {
                    reference, ..
                },
                ResolvedRevision::Git {
                    commit,
                },
            ) => {
                lower_hex(commit, 40)
                    && reference
                        .as_ref()
                        .is_none_or(|r| !lower_hex(r, 40) || r == commit)
            }
            (
                Self::Web {
                    ..
                }
                | Self::Workspace {
                    ..
                }
                | Self::Marketplace {
                    ..
                },
                ResolvedRevision::Snapshot {
                    ..
                },
            ) => true,
            (
                Self::Marketplace {
                    canonical_reference: Some(_),
                    ..
                },
                ResolvedRevision::MarketplaceGit {
                    commit, ..
                },
            ) => lower_hex(commit, 40),
            _ => false,
        };
        if matches {
            Ok(())
        } else {
            Err(ProvenanceError::InvalidResolution)
        }
    }
}

fn pack_path(value: &str) -> bool {
    crate::pack_source::check_path(value, true).is_ok()
}

fn public_url(value: &str) -> bool {
    crate::pack_source::https_url(value).is_ok()
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn github_component(value: &str) -> bool {
    safe_segment(value) && !value.bytes().any(|b| b.is_ascii_uppercase())
}

fn git_ref(value: &str) -> bool {
    value.len() <= 255
        && !value.starts_with('-')
        && !value.starts_with("refs/")
        && !value.contains("..")
        && value.split('/').all(|component| {
            safe_segment(component)
                && !component.starts_with('.')
                && !component.ends_with('.')
                && !component.ends_with(".lock")
        })
}

fn valid_version(value: &str) -> bool {
    value.len() <= 128 && exact_semver(value)
}

/// Exact resolution, not a branch, tag, version range, or `latest` marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResolvedRevision {
    #[serde(rename = "github")]
    GitHub {
        commit: String,
    },
    #[serde(rename = "clawhub")]
    ClawHub {
        version: String,
    },
    Git {
        commit: String,
    },
    Snapshot {
        source_digest: Sha256Digest,
    },
    /// A live configured Git marketplace revision and the exact selected item snapshot.
    MarketplaceGit {
        commit: String,
        source_digest: Sha256Digest,
    },
    /// Digest identifying the immutable embedded input (before materialization).
    Embedded {
        bundle_digest: Sha256Digest,
    },
}

/// A verified-by-the-caller installation receipt, not a signature or trust grant.
/// Use `install_plan::StagedSkill::initial_record` to derive the tree digest from bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RecordWire")]
pub struct InstalledSkill {
    schema_version: u32,
    id: InstalledSkillId,
    requested: RequestedSelector,
    resolved: ResolvedRevision,
    tree_digest: Sha256Digest,
    installed_at_ms: u64,
    updated_at_ms: u64,
}

impl InstalledSkill {
    pub(crate) fn new(
        id: InstalledSkillId,
        requested: RequestedSelector,
        resolved: ResolvedRevision,
        tree_digest: Sha256Digest,
        installed_at_ms: u64,
        updated_at_ms: u64,
    ) -> Result<Self, ProvenanceError> {
        requested.validate_resolution(&resolved)?;
        if updated_at_ms < installed_at_ms {
            return Err(ProvenanceError::InvalidTimestamps);
        }
        Ok(Self {
            schema_version: INSTALLED_SKILL_SCHEMA_VERSION,
            id,
            requested,
            resolved,
            tree_digest,
            installed_at_ms,
            updated_at_ms,
        })
    }

    pub fn id(&self) -> &InstalledSkillId {
        &self.id
    }

    pub fn requested(&self) -> &RequestedSelector {
        &self.requested
    }

    pub fn resolved(&self) -> &ResolvedRevision {
        &self.resolved
    }

    /// Set the materialization time at publication, not when review began.
    pub fn record_materialized_at(&mut self, now_ms: u64, first_install: bool) {
        self.updated_at_ms = self.updated_at_ms.max(now_ms);
        if first_install {
            self.installed_at_ms = self.updated_at_ms;
        }
    }

    pub fn tree_digest(&self) -> Sha256Digest {
        self.tree_digest
    }

    pub fn installed_at_ms(&self) -> u64 {
        self.installed_at_ms
    }

    pub fn updated_at_ms(&self) -> u64 {
        self.updated_at_ms
    }

    /// Fetch/stage only this locator for a normal update. A tag is resolved
    /// once at initial installation and never followed afterwards.
    pub(crate) fn update_selector(&self) -> RequestedSelector {
        let mut selector = self.requested.clone();
        if selector.tracking() == UpdateTracking::Pinned {
            match (&mut selector, &self.resolved) {
                (
                    RequestedSelector::GitHub {
                        revision, ..
                    },
                    ResolvedRevision::GitHub {
                        commit,
                    },
                ) => {
                    *revision = GitHubRequest::Commit {
                        oid: commit.clone(),
                    };
                }
                (
                    RequestedSelector::ClawHub {
                        ..
                    },
                    ResolvedRevision::ClawHub {
                        ..
                    },
                ) => (),
                (
                    RequestedSelector::Git {
                        reference, ..
                    },
                    ResolvedRevision::Git {
                        commit,
                    },
                ) => {
                    *reference = Some(commit.clone());
                }
                _ => unreachable!("validated provenance pairs a selector with its backend"),
            }
        }
        selector
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordWire {
    schema_version: u32,
    id: InstalledSkillId,
    requested: RequestedSelector,
    resolved: ResolvedRevision,
    tree_digest: Sha256Digest,
    installed_at_ms: u64,
    updated_at_ms: u64,
}

impl TryFrom<RecordWire> for InstalledSkill {
    type Error = ProvenanceError;

    fn try_from(wire: RecordWire) -> Result<Self, Self::Error> {
        if wire.schema_version != INSTALLED_SKILL_SCHEMA_VERSION {
            return Err(ProvenanceError::UnsupportedSchema);
        }
        Self::new(
            wire.id,
            wire.requested,
            wire.resolved,
            wire.tree_digest,
            wire.installed_at_ms,
            wire.updated_at_ms,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvenanceError {
    UnsupportedSchema,
    InvalidInstallName,
    InvalidSelector,
    InvalidResolution,
    InvalidDigest,
    InvalidTimestamps,
}

impl fmt::Display for ProvenanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedSchema => "unsupported skill install provenance schema",
            Self::InvalidInstallName => "invalid installed skill name",
            Self::InvalidSelector => "invalid canonical skill selector",
            Self::InvalidResolution => "invalid revision for the requested skill selector",
            Self::InvalidDigest => "expected a lowercase SHA-256 digest",
            Self::InvalidTimestamps => "latest install timestamp precedes original install",
        })
    }
}

impl std::error::Error for ProvenanceError {}
