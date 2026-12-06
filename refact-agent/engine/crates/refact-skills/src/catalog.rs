//! Normalize public catalog discovery responses without transport or credentials.
//!
//! `docs/marketplace-catalog` defines the wire contracts. The caller gates requests
//! on discovery access, enforces body limits while reading, and owns retry timing
//! and multi-page traversal (including visited-token and total-call limits).
//! Neither display metadata nor typed resolution candidates are trusted packages.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_CATALOG_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_CATALOG_ROWS: usize = 200;
const MAX_ID_BYTES: usize = 512;
const MAX_SEGMENT_BYTES: usize = 128;
const MAX_URL_BYTES: usize = 2048;
const MAX_CURSOR_BYTES: usize = 1024;
const MAX_NAME_BYTES: usize = 256;
const MAX_DESCRIPTION_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogProvider {
    SkillsSh,
    #[serde(rename = "clawhub")]
    ClawHub,
    #[serde(rename = "skillsmp")]
    SkillsMp,
    Smithery,
    #[serde(rename = "agentskills-codes")]
    AgentSkillsCodes,
    #[serde(rename = "skillmd")]
    SkillMd,
    #[serde(rename = "openai-plugins")]
    OpenAiPlugins,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogOperation {
    Browse,
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryAccess {
    Anonymous,
    ProvisioningRequired,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PackageSupport {
    BrowsingOnly,
    CandidateLocators,
}

impl CatalogProvider {
    pub const fn discovery_access(self, operation: CatalogOperation) -> DiscoveryAccess {
        match (self, operation) {
            (Self::SkillsSh | Self::Smithery, _) => DiscoveryAccess::ProvisioningRequired,
            (Self::SkillsMp, CatalogOperation::Browse)
            | (Self::OpenAiPlugins, CatalogOperation::Search)
            | (Self::Custom, _) => DiscoveryAccess::Unsupported,
            _ => DiscoveryAccess::Anonymous,
        }
    }

    pub const fn package_support(self) -> PackageSupport {
        match self {
            Self::ClawHub | Self::SkillsMp | Self::OpenAiPlugins | Self::Custom => {
                PackageSupport::CandidateLocators
            }
            _ => PackageSupport::BrowsingOnly,
        }
    }
}

/// The cursor is opaque and must be encoded as a query parameter by transport.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum PageToken {
    Page { page: u64 },
    Cursor { cursor: String },
    Offset { offset: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogKind {
    Skill,
}

/// Candidate locators only. The resolver must independently validate the exact
/// origin, version/ref, and package integrity before using one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ResolutionCandidate {
    #[serde(rename = "clawhub-version")]
    ClawHubVersion {
        owner_handle: String,
        slug: String,
        version: String,
    },
    #[serde(rename = "github-skill-url")]
    GitHubSkillUrl { url: String },
    GitTreeSkill {
        repository: String,
        commit: String,
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogItem {
    pub provider_id: CatalogProvider,
    pub external_id: String,
    pub kind: CatalogKind,
    pub name: String,
    pub description: Option<String>,
    pub version: Option<String>,
    /// Display only; never use for resolution or transport.
    pub catalog_url: Option<String>,
    pub resolution: Option<ResolutionCandidate>,
}

impl CatalogItem {
    /// Use the provider-scoped identity for deduplication across pages/sources.
    pub fn identity(&self) -> (CatalogProvider, &str) {
        (self.provider_id, &self.external_id)
    }
}

/// Never includes response text, authentication details, or raw headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "kebab-case")]
pub enum CatalogDiagnostic {
    UnsupportedOperation,
    TransportFailure,
    ProviderBusy,
    RateBudgetExhausted,
    PaginationLimit,
    InvalidConfiguration,
    ProvisioningRequired,
    RateLimited {
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_after_seconds: Option<u64>,
    },
    HttpFailure {
        status: u16,
    },
    ProviderFailure,
    ResponseTooLarge,
    TooManyRows,
    InvalidResponse,
    InvalidPagination,
    SkippedRows {
        count: usize,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogPage {
    pub items: Vec<CatalogItem>,
    pub next_page: Option<PageToken>,
    pub diagnostics: Vec<CatalogDiagnostic>,
}

impl CatalogPage {
    pub fn with_diagnostic(diagnostic: CatalogDiagnostic) -> Self {
        Self {
            diagnostics: vec![diagnostic],
            ..Self::default()
        }
    }
}

pub struct DiscoveryResponse<'a> {
    pub status: u16,
    /// Only the Retry-After header value, looked up case-insensitively by the
    /// caller. This parser reports delta-seconds; transport handles HTTP dates.
    pub retry_after: Option<&'a str>,
    /// Decoded response body, still subject to the parser's byte limit.
    pub body: &'a [u8],
}

/// Normalize one response to an allowed discovery request. For provisioned
/// providers this can parse their successful documented shape; it does not imply
/// anonymous access. Pass `None` as `requested_page` for the initial request
/// (page 0 on Skills.sh, page 1 on SkillsMP/Smithery, offset 0 on AgentSkills.codes).
///
/// Keep upstream ordering and the first valid row per provider-scoped identity.
/// Never combine fields across duplicates. Pagination counts the original wire
/// rows, including invalid or duplicate entries, not the normalized item count.
pub fn normalize_response(
    provider: CatalogProvider,
    operation: CatalogOperation,
    requested_page: Option<&PageToken>,
    response: DiscoveryResponse<'_>,
) -> CatalogPage {
    let access = provider.discovery_access(operation);
    if access == DiscoveryAccess::Unsupported {
        return CatalogPage::with_diagnostic(CatalogDiagnostic::UnsupportedOperation);
    }
    let status_diagnostic = match response.status {
        200 => None,
        429 => Some(CatalogDiagnostic::RateLimited {
            retry_after_seconds: response.retry_after.and_then(retry_after_seconds),
        }),
        401 | 403 if access == DiscoveryAccess::ProvisioningRequired => {
            Some(CatalogDiagnostic::ProvisioningRequired)
        }
        status => Some(CatalogDiagnostic::HttpFailure {
            status,
        }),
    };
    if let Some(diagnostic) = status_diagnostic {
        return CatalogPage::with_diagnostic(diagnostic);
    }
    if response.body.len() > MAX_CATALOG_BODY_BYTES {
        return CatalogPage::with_diagnostic(CatalogDiagnostic::ResponseTooLarge);
    }
    let Ok(body) = serde_json::from_slice::<Value>(response.body) else {
        return CatalogPage::with_diagnostic(CatalogDiagnostic::InvalidResponse);
    };
    let rows = match wire_rows(provider, operation, &body) {
        Ok(rows) => rows,
        Err(diagnostic) => return CatalogPage::with_diagnostic(diagnostic),
    };
    if rows.len() > MAX_CATALOG_ROWS {
        return CatalogPage::with_diagnostic(CatalogDiagnostic::TooManyRows);
    }

    let mut page = CatalogPage::default();
    match continuation(provider, operation, requested_page, &body, rows.len()) {
        Ok(next_page) => page.next_page = next_page,
        Err(InvalidPagination) => page.diagnostics.push(CatalogDiagnostic::InvalidPagination),
    }
    let mut seen = HashSet::with_capacity(rows.len());
    let mut skipped = 0;
    for row in rows {
        match normalize_item(provider, operation, row) {
            Some(item) if seen.insert(item.external_id.clone()) => page.items.push(item),
            Some(_) => (),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        page.diagnostics.push(CatalogDiagnostic::SkippedRows {
            count: skipped,
        });
    }
    page
}

fn retry_after_seconds(header: &str) -> Option<u64> {
    // A u64 contains at most 20 decimal digits, plus optional header whitespace.
    if header.len() > 64 {
        return None;
    }
    let value = header.trim_matches([' ', '\t']);
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

fn wire_rows(
    provider: CatalogProvider,
    operation: CatalogOperation,
    body: &Value,
) -> Result<&[Value], CatalogDiagnostic> {
    use CatalogOperation::*;
    use CatalogProvider::*;
    let value = match (provider, operation) {
        (SkillsSh, _) => &body["data"],
        (ClawHub, Browse) => &body["items"],
        (ClawHub, Search) => &body["results"],
        (SkillsMp, _) => {
            match body["success"].as_bool() {
                Some(true) => (),
                Some(false) => return Err(CatalogDiagnostic::ProviderFailure),
                None => return Err(CatalogDiagnostic::InvalidResponse),
            }
            &body["data"]["skills"]
        }
        (Smithery | AgentSkillsCodes, _) => &body["skills"],
        (SkillMd, _) => &body["items"],
        (OpenAiPlugins | Custom, _) => return Err(CatalogDiagnostic::UnsupportedOperation),
    };
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or(CatalogDiagnostic::InvalidResponse)
}

struct InvalidPagination;

fn continuation(
    provider: CatalogProvider,
    operation: CatalogOperation,
    requested: Option<&PageToken>,
    body: &Value,
    row_count: usize,
) -> Result<Option<PageToken>, InvalidPagination> {
    use CatalogOperation::*;
    use CatalogProvider::*;
    match (provider, operation) {
        (SkillsSh | ClawHub | SkillMd, Search) => {
            if requested.is_some() {
                Err(InvalidPagination)
            } else {
                Ok(None)
            }
        }
        (ClawHub, Browse) => {
            let previous = match requested {
                None => None,
                Some(PageToken::Cursor {
                    cursor,
                }) if bounded(cursor, MAX_CURSOR_BYTES) => Some(cursor.as_str()),
                _ => return Err(InvalidPagination),
            };
            match body.get("nextCursor") {
                Some(Value::Null) => Ok(None),
                Some(Value::String(cursor))
                    if bounded(cursor, MAX_CURSOR_BYTES) && previous != Some(cursor.as_str()) =>
                {
                    Ok(Some(PageToken::Cursor {
                        cursor: cursor.to_owned(),
                    }))
                }
                _ => Err(InvalidPagination),
            }
        }
        (SkillsSh, Browse) => {
            let pagination = &body["pagination"];
            page_token(requested, 0, &pagination["page"], |_| {
                pagination["hasMore"].as_bool()
            })
        }
        (SkillsMp, _) => {
            let pagination = &body["data"]["pagination"];
            page_token(requested, 1, &pagination["page"], |_| {
                // Totals may be approximate or capped; only hasNext is authoritative.
                pagination["hasNext"].as_bool()
            })
        }
        (Smithery, _) => {
            let pagination = &body["pagination"];
            page_token(requested, 1, &pagination["currentPage"], |page| {
                Some(page < pagination["totalPages"].as_u64()?)
            })
        }
        (SkillMd, Browse) => {
            let expected = match requested {
                None => 0,
                Some(PageToken::Offset {
                    offset,
                }) => *offset,
                _ => return Err(InvalidPagination),
            };
            let offset = body["offset"]
                .as_u64()
                .filter(|o| *o == expected)
                .ok_or(InvalidPagination)?;
            let limit = body["limit"]
                .as_u64()
                .filter(|l| *l > 0 && *l <= MAX_CATALOG_ROWS as u64)
                .ok_or(InvalidPagination)?;
            let count = row_count as u64;
            if count > limit {
                return Err(InvalidPagination);
            }
            if count == limit {
                Ok(Some(PageToken::Offset {
                    offset: offset.checked_add(count).ok_or(InvalidPagination)?,
                }))
            } else {
                Ok(None)
            }
        }
        (OpenAiPlugins | Custom, _) => Err(InvalidPagination),
        (AgentSkillsCodes, _) => {
            let expected = match requested {
                None => 0,
                Some(PageToken::Offset {
                    offset,
                }) => *offset,
                _ => return Err(InvalidPagination),
            };
            let offset = body["offset"]
                .as_u64()
                .filter(|o| *o == expected)
                .ok_or(InvalidPagination)?;
            let total = body["total"].as_u64().ok_or(InvalidPagination)?;
            let next = offset
                .checked_add(row_count as u64)
                .ok_or(InvalidPagination)?;
            Ok(
                (row_count != 0 && next < total).then_some(PageToken::Offset {
                    offset: next,
                }),
            )
        }
    }
}

fn page_token(
    requested: Option<&PageToken>,
    first: u64,
    echoed_page: &Value,
    has_more: impl FnOnce(u64) -> Option<bool>,
) -> Result<Option<PageToken>, InvalidPagination> {
    let expected = match requested {
        None => first,
        Some(PageToken::Page {
            page,
        }) if *page >= first => *page,
        _ => return Err(InvalidPagination),
    };
    let page = echoed_page
        .as_u64()
        .filter(|p| *p == expected)
        .ok_or(InvalidPagination)?;
    if has_more(page).ok_or(InvalidPagination)? {
        Ok(Some(PageToken::Page {
            page: page.checked_add(1).ok_or(InvalidPagination)?,
        }))
    } else {
        Ok(None)
    }
}

fn normalize_item(
    provider: CatalogProvider,
    operation: CatalogOperation,
    row: &Value,
) -> Option<CatalogItem> {
    use CatalogProvider::*;
    let mut item = CatalogItem {
        provider_id: provider,
        external_id: String::new(),
        kind: CatalogKind::Skill,
        name: String::new(),
        description: description(&row["description"]),
        version: None,
        catalog_url: None,
        resolution: None,
    };
    let name = match provider {
        SkillsSh => {
            item.external_id = text(&row["id"], MAX_ID_BYTES)?.to_owned();
            item.catalog_url = catalog_url(&row["url"], "https://skills.sh/");
            &row["name"]
        }
        ClawHub => {
            let owner = segment(&row["ownerHandle"])?;
            let slug = segment(&row["slug"])?;
            item.external_id = format!("{owner}/{slug}");
            let version = match operation {
                CatalogOperation::Browse => &row["latestVersion"]["version"],
                CatalogOperation::Search => &row["version"],
            };
            item.version = text(version, MAX_SEGMENT_BYTES).map(str::to_owned);
            item.resolution = item
                .version
                .as_deref()
                .filter(|v| exact_semver(v))
                .map(|version| ResolutionCandidate::ClawHubVersion {
                    owner_handle: owner.to_owned(),
                    slug: slug.to_owned(),
                    version: version.to_owned(),
                });
            item.description = description(&row["summary"]);
            &row["displayName"]
        }
        SkillsMp => {
            item.external_id = text(&row["id"], MAX_ID_BYTES)?.to_owned();
            item.catalog_url = catalog_url(&row["skillUrl"], "https://skillsmp.com/");
            item.resolution = github_tree_candidate(&row["githubUrl"]);
            &row["name"]
        }
        Smithery => {
            let namespace = segment(&row["namespace"])?;
            let slug = segment(&row["slug"])?;
            item.external_id = format!("{namespace}/{slug}");
            &row["displayName"]
        }
        AgentSkillsCodes => {
            item.external_id = row["id"].as_u64()?.to_string();
            item.catalog_url = segment(&row["slug"])
                .map(|slug| format!("https://agentskills.codes/skills/{slug}"));
            &row["name"]
        }
        SkillMd => {
            let (owner, name) = text(&row["slug"], MAX_ID_BYTES)?.split_once('/')?;
            if !safe_segment(owner) || !safe_segment(name) {
                return None;
            }
            item.external_id = format!("{owner}/{name}");
            item.catalog_url = Some(format!("https://skillmd.com/skills/{owner}/{name}"));
            &row["title"]
        }
        OpenAiPlugins | Custom => return None,
    };
    item.name = text(name, MAX_NAME_BYTES)?.to_owned();
    Some(item)
}

pub(crate) fn bounded(s: &str, max_bytes: usize) -> bool {
    s.len() <= max_bytes && !s.trim().is_empty() && !s.chars().any(char::is_control)
}

fn text(value: &Value, max_bytes: usize) -> Option<&str> {
    value.as_str().filter(|s| bounded(s, max_bytes))
}

pub(crate) fn description(value: &Value) -> Option<String> {
    let s = value.as_str()?;
    (s.len() <= MAX_DESCRIPTION_BYTES
        && !s.trim().is_empty()
        && !s
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n')))
    .then(|| s.to_owned())
}

pub(crate) fn safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_SEGMENT_BYTES
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn segment(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| safe_segment(s))
}

fn catalog_url(value: &Value, origin: &str) -> Option<String> {
    let url = text(value, MAX_URL_BYTES)?;
    let path = url.strip_prefix(origin)?;
    // Keep provider-owned HTTPS paths only, without a query/fragment, userinfo,
    // percent escapes, backslashes, or other transport-sensitive components.
    path.split('/').all(safe_segment).then(|| url.to_owned())
}

pub(crate) fn github_tree_candidate(value: &Value) -> Option<ResolutionCandidate> {
    let url = text(value, MAX_URL_BYTES)?;
    let path = url.strip_prefix("https://github.com/")?;
    if !path.split('/').all(safe_segment) {
        return None;
    }
    let mut segments = path.split('/');
    let (_owner, _repository) = (segments.next()?, segments.next()?);
    if segments.next()? != "tree" {
        return None;
    }
    // Require a ref and at least one path component; do not choose a ref/path
    // split here. The resolver must reject ambiguous splits and pin the result.
    let (_ref_or_prefix, _path_or_suffix) = (segments.next()?, segments.next()?);
    Some(ResolutionCandidate::GitHubSkillUrl {
        url: url.to_owned(),
    })
}

pub(crate) fn exact_semver(s: &str) -> bool {
    fn integer(s: &str) -> bool {
        !s.is_empty() && (s == "0" || !s.starts_with('0')) && s.bytes().all(|b| b.is_ascii_digit())
    }
    fn identifiers(s: &str, prerelease: bool) -> bool {
        s.split('.').all(|id| {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && (!prerelease || !id.bytes().all(|b| b.is_ascii_digit()) || integer(id))
        })
    }
    let core_and_pre = if let Some((prefix, build)) = s.split_once('+') {
        if !identifiers(build, false) {
            return false;
        }
        prefix
    } else {
        s
    };
    let core = if let Some((core, pre)) = core_and_pre.split_once('-') {
        if !identifiers(pre, true) {
            return false;
        }
        core
    } else {
        core_and_pre
    };
    let mut parts = core.split('.');
    (0..3).all(|_| parts.next().is_some_and(integer)) && parts.next().is_none()
}
