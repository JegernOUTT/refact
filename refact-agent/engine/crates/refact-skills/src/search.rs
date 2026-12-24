//! Offline search over already-resolved installed skills and normalized catalog hits.
//!
//! Callers choose the scoped resolver input and whether to obtain catalog results at
//! all. A candidate key is a lookup hint, not proof of authorization, activation,
//! or integrity. Recheck the current candidate and scope when inspecting by key.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::catalog::{CatalogProvider, ResolutionCandidate};
use crate::catalog_service::{CatalogHit, CatalogResults};
use crate::{CommandSource, ResolvedSkill, SkillResolution};

pub const MAX_SEARCH_QUERY_BYTES: usize = 256;
pub const MAX_SEARCH_RESULTS: usize = 20;
pub const MAX_ALTERNATE_SOURCES: usize = 8;
const MAX_NAME_BYTES: usize = 512;
const MAX_DESCRIPTION_BYTES: usize = 512;
const MAX_SOURCE_ID_BYTES: usize = 128;
const MAX_VERSION_BYTES: usize = 128;

/// A SHA-256 digest of a complete pack under the caller's canonical digest scheme.
/// Only construct this from trusted verification of this specific candidate. A
/// provider claim, matching locator, pinned ref, or SKILL.md hash is not evidence
/// of full-pack equality. All digests in one search must use the same scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VerifiedPackDigest([u8; 32]);

impl VerifiedPackDigest {
    pub fn from_verified_sha256(digest: [u8; 32]) -> Self {
        Self(digest)
    }
}

/// Stable for the same source record (and installed path or catalog version and
/// locator), independent of rank, query, display labels, and attached evidence.
/// Clients should treat its format as opaque. It is not a content digest or secret.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct CandidateKey(String);

impl CandidateKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    Installed,
    VerifiedPack,
    DiscoveryLead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    User,
    Project,
    Chat,
    Catalog,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SearchSource {
    Agents,
    Claude,
    Refact,
    InstalledPlugin,
    ConfiguredRoot,
    Editor,
    Catalog {
        provider: CatalogProvider,
        source_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchProvenance {
    pub candidate_key: CandidateKey,
    pub kind: SearchKind,
    pub scope: SearchScope,
    pub source: SearchSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    #[serde(flatten)]
    pub primary: SearchProvenance,
    pub name: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub alternatives: Vec<SearchProvenance>,
}

#[derive(Clone, Copy)]
enum Record<'a> {
    Installed(&'a ResolvedSkill),
    Catalog(&'a CatalogHit),
}

/// Borrowed input, intentionally not serializable. Only `SearchResult` is the
/// metadata projection; the caller retains the original records for lookup.
#[derive(Clone, Copy)]
pub struct SearchCandidate<'a> {
    record: Record<'a>,
    verified: Option<VerifiedPackDigest>,
}

/// Search only active resolver winners eligible for model discovery. An installed
/// winner is validated locally but not necessarily a pack of verified origin.
pub fn installed_candidates(
    resolution: &SkillResolution,
) -> impl Iterator<Item = SearchCandidate<'_>> {
    resolution
        .winners
        .values()
        .filter_map(SearchCandidate::installed)
}

/// Project supplied catalog results only. The discovery service may group by an
/// exact locator; that is not pack verification. Flatten every group and search
/// its records independently until the caller has actual equality evidence.
pub fn catalog_candidates(results: &CatalogResults) -> impl Iterator<Item = SearchCandidate<'_>> {
    results.groups.iter().flat_map(|group| {
        std::iter::once(&group.primary)
            .chain(&group.alternatives)
            .map(SearchCandidate::catalog)
    })
}

impl<'a> SearchCandidate<'a> {
    /// Adapt one active resolver winner; the caller must already have scoped it.
    pub fn installed(skill: &'a ResolvedSkill) -> Option<Self> {
        let index = &skill.full.index;
        (index.user_invocable && !index.disable_model_invocation).then_some(Self {
            record: Record::Installed(skill),
            verified: None,
        })
    }

    pub fn catalog(hit: &'a CatalogHit) -> Self {
        Self {
            record: Record::Catalog(hit),
            verified: None,
        }
    }

    /// Attach evidence for this specific source record. For catalog candidates
    /// this changes the result kind to `VerifiedPack`, not an install decision.
    pub fn with_verified_pack(mut self, digest: VerifiedPackDigest) -> Self {
        self.verified = Some(digest);
        self
    }

    /// Source metadata can be projected explicitly by callers that expose URL leads.
    pub fn catalog_item(&self) -> Option<&'a crate::catalog::CatalogItem> {
        match self.record {
            Record::Catalog(hit) => Some(&hit.item),
            _ => None,
        }
    }

    pub fn candidate_key(&self) -> CandidateKey {
        fn add(hash: &mut Sha256, field: impl AsRef<[u8]>) {
            let field = field.as_ref();
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        let mut hash = Sha256::new();
        hash.update(b"refact-skill-search-key-v1\0");
        match self.record {
            Record::Installed(skill) => {
                add(&mut hash, "installed");
                add(&mut hash, &skill.full.index.name);
                add(&mut hash, skill.path.as_os_str().as_encoded_bytes());
                use CommandSource::*;
                let source_tag = match &skill.full.index.source {
                    BuiltinRefact => "builtin-refact", // Not an installed search candidate.
                    GlobalAgents => "user-agents",
                    GlobalClaude => "user-claude",
                    GlobalRefact => "user-refact",
                    ProjectAgents(_) => "project-agents",
                    ProjectClaude(_) => "project-claude",
                    ProjectRefact(_) => "project-refact",
                    InstalledPlugin(_) => "user-plugin",
                    AdditionalSkills {
                        project: Some(_), ..
                    } => "project-configured",
                    AdditionalSkills {
                        project: None, ..
                    } => "user-configured",
                    LentByEditor(_) => "chat-editor",
                };
                add(&mut hash, source_tag);
            }
            Record::Catalog(hit) => {
                add(&mut hash, "catalog");
                // Both the service source id (e.g. separate custom manifests) and
                // provider identity participate; external IDs are source-local.
                let provider = serde_json::to_string(&hit.item.provider_id)
                    .expect("catalog provider serializes as a string");
                add(&mut hash, provider);
                add(&mut hash, &hit.source_id);
                add(&mut hash, &hit.item.external_id);
                add(&mut hash, hit.item.version.as_deref().unwrap_or_default());
                match &hit.item.resolution {
                    None => add(&mut hash, "no-locator"),
                    Some(ResolutionCandidate::ClawHubVersion {
                        owner_handle,
                        slug,
                        version,
                    }) => {
                        add(&mut hash, "clawhub-version");
                        add(&mut hash, owner_handle);
                        add(&mut hash, slug);
                        add(&mut hash, version);
                    }
                    Some(ResolutionCandidate::GitHubSkillUrl {
                        url,
                    }) => {
                        add(&mut hash, "github-skill-url");
                        add(&mut hash, url);
                    }
                    Some(ResolutionCandidate::GitTreeSkill {
                        repository,
                        commit,
                        path,
                    }) => {
                        add(&mut hash, "git-tree-skill");
                        add(&mut hash, repository);
                        add(&mut hash, commit);
                        add(&mut hash, path);
                    }
                }
            }
        }
        CandidateKey(format!("sk1_{:x}", hash.finalize()))
    }

    fn kind(&self) -> SearchKind {
        match self.record {
            Record::Installed(_) => SearchKind::Installed,
            Record::Catalog(_) if self.verified.is_some() => SearchKind::VerifiedPack,
            Record::Catalog(_) => SearchKind::DiscoveryLead,
        }
    }

    fn provenance(&self, candidate_key: CandidateKey) -> SearchProvenance {
        use CommandSource::*;
        use SearchScope::{Catalog, Chat, Project, User};
        let (scope, source) = match self.record {
            Record::Installed(skill) => match &skill.full.index.source {
                GlobalAgents => (User, SearchSource::Agents),
                GlobalClaude => (User, SearchSource::Claude),
                GlobalRefact | BuiltinRefact => (User, SearchSource::Refact),
                ProjectAgents(_) => (Project, SearchSource::Agents),
                ProjectClaude(_) => (Project, SearchSource::Claude),
                ProjectRefact(_) => (Project, SearchSource::Refact),
                InstalledPlugin(_) => (User, SearchSource::InstalledPlugin),
                AdditionalSkills {
                    project, ..
                } => (
                    if project.is_some() { Project } else { User },
                    SearchSource::ConfiguredRoot,
                ),
                LentByEditor(_) => (Chat, SearchSource::Editor),
            },
            Record::Catalog(hit) => (
                Catalog,
                SearchSource::Catalog {
                    provider: hit.item.provider_id,
                    source_id: display_text(&hit.source_id, MAX_SOURCE_ID_BYTES),
                },
            ),
        };
        SearchProvenance {
            candidate_key,
            kind: self.kind(),
            scope,
            source,
        }
    }

    fn display(&self, candidate_key: CandidateKey) -> SearchResult {
        let (name, description, version) = match self.record {
            Record::Installed(skill) => (
                skill.full.index.name.as_str(),
                // Claude can derive the index description from the first body
                // line. Use only explicit frontmatter, never the fallback.
                skill
                    .full
                    .frontmatter
                    .get("description")
                    .and_then(|v| v.as_str()),
                None,
            ),
            Record::Catalog(hit) => (
                hit.item.name.as_str(),
                hit.item.description.as_deref(),
                hit.item.version.as_deref(),
            ),
        };
        SearchResult {
            primary: self.provenance(candidate_key),
            name: display_text(name, MAX_NAME_BYTES),
            description: description
                .map(|s| display_text(s, MAX_DESCRIPTION_BYTES))
                .filter(|s| !s.is_empty()),
            version: version
                .map(|s| display_text(s, MAX_VERSION_BYTES))
                .filter(|s| !s.is_empty()),
            alternatives: Vec::new(),
        }
    }
}

pub(crate) fn display_text(s: &str, max_bytes: usize) -> String {
    // Bound scanning and output, preserving a UTF-8 boundary. These are display
    // strings, not instructions; never copy raw body, paths, or locator fields.
    s[..s.floor_char_boundary(max_bytes)]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Relevance {
    exact_name: bool,
    matched_terms: usize,
    name_terms: usize,
}

fn relevance(phrase: &[String], terms: &HashSet<&str>, result: &SearchResult) -> Relevance {
    let name = tokens(&result.name);
    let description = tokens(result.description.as_deref().unwrap_or_default());
    let name_terms = terms
        .iter()
        .filter(|&&t| name.iter().any(|n| n == t))
        .count();
    let matched_terms = terms
        .iter()
        .filter(|&&t| name.iter().any(|n| n == t) || description.iter().any(|d| d == t))
        .count();
    Relevance {
        exact_name: name == phrase,
        matched_terms,
        name_terms,
    }
}

/// Case-insensitive lexical search. Rank by exact name, query term coverage,
/// name matches, then installed/verified/lead and stable lexical tie breakers.
/// Empty/non-word or oversized queries and a zero limit return no results.
/// Matching uses only the bounded name and description displayed in the result.
/// Equivalent verified records can contribute alternate provenance even when
/// only one of their display labels matches the query.
pub fn search_skills<'a>(
    query: &str,
    candidates: impl IntoIterator<Item = SearchCandidate<'a>>,
    limit: usize,
) -> Vec<SearchResult> {
    search_skills_bounded(query, candidates, limit.min(MAX_SEARCH_RESULTS))
}

pub fn search_skills_bounded<'a>(
    query: &str,
    candidates: impl IntoIterator<Item = SearchCandidate<'a>>,
    limit: usize,
) -> Vec<SearchResult> {
    let limit = limit.min(128);
    if limit == 0 || query.len() > MAX_SEARCH_QUERY_BYTES {
        return Vec::new();
    }
    let phrase = tokens(query);
    if phrase.is_empty() {
        return Vec::new();
    }
    let terms = phrase.iter().map(String::as_str).collect();
    let mut ranked: Vec<_> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let result = candidate.display(candidate.candidate_key());
            let score = relevance(&phrase, &terms, &result);
            (score.matched_terms > 0 || candidate.verified.is_some()).then_some((
                score,
                result,
                candidate.verified,
            ))
        })
        .collect();
    ranked.sort_unstable_by(|(a_score, a, a_digest), (b_score, b, b_digest)| {
        (
            Reverse(a_score),
            a.primary.kind,
            &a.name,
            &a.primary.candidate_key,
            &a.description,
            &a.version,
            a_digest,
        )
            .cmp(&(
                Reverse(b_score),
                b.primary.kind,
                &b.name,
                &b.primary.candidate_key,
                &b.description,
                &b.version,
                b_digest,
            ))
    });

    let mut groups: HashMap<VerifiedPackDigest, usize> = HashMap::new();
    let mut seen = HashSet::new();
    let mut results: Vec<SearchResult> = Vec::with_capacity(limit);
    for (score, result, digest) in ranked {
        if let Some(i) = digest.and_then(|d| groups.get(&d).copied()) {
            let alternatives = &mut results[i].alternatives;
            if alternatives.len() < MAX_ALTERNATE_SOURCES
                && seen.insert(result.primary.candidate_key.clone())
            {
                alternatives.push(result.primary);
            }
        } else if score.matched_terms > 0
            && results.len() < limit
            && seen.insert(result.primary.candidate_key.clone())
        {
            if let Some(digest) = digest {
                groups.insert(digest, results.len());
            }
            results.push(result);
        }
    }
    results
}
