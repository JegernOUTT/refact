//! Bounded skill discovery for marketplace and tool consumers. No package I/O.
//! Production HTTP is supplied by the engine; application configuration is data.

mod config;
mod requests;

pub use config::{CatalogConfig, CONFIG_FILENAME};
pub use requests::{CatalogHttpResponse, CatalogRequest, CatalogTransport};

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;

use crate::catalog::{
    normalize_response, CatalogDiagnostic, CatalogItem, CatalogOperation, CatalogProvider,
    DiscoveryAccess, DiscoveryResponse, PackageSupport, PageToken, ResolutionCandidate,
    MAX_CATALOG_BODY_BYTES,
};
use requests::{make_request, provider_info, CATALOG_PROVIDERS};

const MAX_QUERY_BYTES: usize = 256;
const MAX_PAGES: usize = 3;
const MAX_ITEMS_PER_PROVIDER: usize = 72;
const MAX_CACHE_ENTRIES: usize = 24;
const CACHE_TTL: Duration = Duration::from_secs(300);
const SHORT_WINDOW: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(86_400);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderState {
    Enabled,
    Disabled,
    SetupRequired,
    Unsupported,
}

#[derive(Debug, Serialize)]
pub struct CatalogProviderReport {
    pub id: String,
    pub label: String,
    pub url: Option<&'static str>,
    pub state: ProviderState,
    pub reason: Option<&'static str>,
    pub package_support: PackageSupport,
    pub item_count: usize,
    pub diagnostics: Vec<CatalogDiagnostic>,
}

#[derive(Debug, Serialize)]
pub struct CatalogHit {
    /// For a local custom manifest, this is `custom:<id>`.
    pub source_id: String,
    #[serde(flatten)]
    pub item: CatalogItem,
}

#[derive(Debug, Serialize)]
pub struct CatalogGroup {
    pub primary: CatalogHit,
    pub alternatives: Vec<CatalogHit>,
}

#[derive(Debug, Serialize)]
pub struct CatalogResults {
    pub operation: CatalogOperation,
    pub providers: Vec<CatalogProviderReport>,
    pub groups: Vec<CatalogGroup>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CatalogInputError {
    InvalidQuery,
    UnknownProvider,
}

/// Owns process-local cache, rate budgets, and per-provider concurrency limits.
/// Reuse one instance across requests. Credentials are supplied per provider by
/// the caller and are never part of a cache key, report, or diagnostic.
pub struct CatalogClient<T> {
    transport: T,
    lanes: HashMap<CatalogProvider, Lane>,
    cache: Mutex<VecDeque<(CacheKey, Cached)>>,
}

#[derive(Default)]
struct Lane {
    in_flight: AsyncMutex<()>,
    rate: Mutex<RateBudget>,
}

#[derive(Default)]
struct RateBudget {
    attempts: VecDeque<Instant>,
    cooldown: Option<(Instant, Duration)>,
}

struct CacheKey {
    provider: CatalogProvider,
    operation: CatalogOperation,
    query: String,
}

struct Cached {
    inserted: Instant,
    items: Vec<CatalogItem>,
    diagnostics: Vec<CatalogDiagnostic>,
}

/// Network capability for a requested normalized provider, independent of credentials.
pub fn provider_needs_network(id: &str) -> Option<bool> {
    if id.starts_with("custom:") {
        return Some(false);
    }
    CATALOG_PROVIDERS
        .into_iter()
        .find(|p| provider_info(*p).id == id)
        .map(|p| p != CatalogProvider::OpenAiPlugins)
}

impl<T: CatalogTransport> CatalogClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            lanes: CATALOG_PROVIDERS
                .into_iter()
                .map(|id| (id, Lane::default()))
                .collect(),
            cache: Mutex::default(),
        }
    }

    /// An empty query browses. Provider-specific failures never erase other lanes.
    /// The credentials callback is only called for enabled providers with a
    /// documented authentication requirement. It must return a current token.
    pub async fn discover(
        &self,
        config: &CatalogConfig,
        query: Option<&str>,
        provider_filter: Option<&str>,
        credentials: impl Fn(CatalogProvider) -> Option<String>,
    ) -> Result<CatalogResults, CatalogInputError> {
        self.discover_inner(config, query, provider_filter, credentials, true)
            .await
    }

    pub async fn discover_offline(
        &self,
        config: &CatalogConfig,
        query: &str,
    ) -> Result<CatalogResults, CatalogInputError> {
        self.discover_inner(config, Some(query), None, |_| None, false)
            .await
    }

    async fn discover_inner(
        &self,
        config: &CatalogConfig,
        query: Option<&str>,
        provider_filter: Option<&str>,
        credentials: impl Fn(CatalogProvider) -> Option<String>,
        network: bool,
    ) -> Result<CatalogResults, CatalogInputError> {
        use CatalogOperation::*;
        let raw = query.unwrap_or_default();
        if raw.len() > MAX_QUERY_BYTES || raw.chars().any(char::is_control) {
            return Err(CatalogInputError::InvalidQuery);
        }
        let query = raw.trim();
        let operation = if query.is_empty() { Browse } else { Search };
        let matches_filter = |id: &str| provider_filter.is_none_or(|filter| filter == id);
        let remote = CATALOG_PROVIDERS
            .into_iter()
            .filter(|p| matches_filter(provider_info(*p).id))
            .map(|provider| {
                self.discover_provider(config, provider, operation, query, &credentials, network)
            });
        let mut results = futures::future::join_all(remote).await;
        for source in config
            .custom
            .iter()
            .filter(|source| matches_filter(&source.id))
        {
            let mut report = CatalogProviderReport {
                id: source.id.clone(),
                label: source.label.clone(),
                url: None,
                state: ProviderState::Enabled,
                reason: None,
                package_support: PackageSupport::CandidateLocators,
                item_count: 0,
                diagnostics: Vec::new(),
            };
            let items = if source.enabled {
                filter_local(&mut report, &source.items, query)
            } else {
                report.state = ProviderState::Disabled;
                report.reason = Some("Disabled in the local catalog configuration.");
                Vec::new()
            };
            results.push((report, items));
        }
        if results.is_empty() {
            return Err(CatalogInputError::UnknownProvider);
        }
        let mut providers = Vec::with_capacity(results.len());
        let mut hits = Vec::new();
        for (report, items) in results {
            hits.extend(items.into_iter().map(|item| CatalogHit {
                source_id: report.id.clone(),
                item,
            }));
            providers.push(report);
        }
        Ok(CatalogResults {
            operation,
            providers,
            groups: group_hits(hits),
        })
    }

    async fn discover_provider(
        &self,
        config: &CatalogConfig,
        provider: CatalogProvider,
        operation: CatalogOperation,
        query: &str,
        credentials: &impl Fn(CatalogProvider) -> Option<String>,
        network: bool,
    ) -> (CatalogProviderReport, Vec<CatalogItem>) {
        let info = provider_info(provider);
        let mut report = CatalogProviderReport {
            id: info.id.into(),
            label: info.label.into(),
            url: Some(info.url),
            state: ProviderState::Enabled,
            reason: None,
            package_support: provider.package_support(),
            item_count: 0,
            diagnostics: Vec::new(),
        };
        if !config.is_enabled(provider) {
            report.state = ProviderState::Disabled;
            report.reason = Some("Disabled in the local catalog configuration.");
            return (report, Vec::new());
        }
        // The snapshot is searched locally, not via an upstream search API.
        if provider == CatalogProvider::OpenAiPlugins {
            let items = filter_local(&mut report, config::openai_snapshot(), query);
            return (report, items);
        }
        if !network {
            let items =
                if let Some((items, diagnostics)) = self.cache_get(provider, operation, query) {
                    report.item_count = items.len();
                    report.diagnostics = diagnostics;
                    items
                } else {
                    report.reason = Some("Offline mode; no cached response for this query.");
                    Vec::new()
                };
            return (report, items);
        }
        let token = match provider.discovery_access(operation) {
            DiscoveryAccess::Unsupported => {
                report.state = ProviderState::Unsupported;
                report.reason = Some("This provider requires a keyword query.");
                report
                    .diagnostics
                    .push(CatalogDiagnostic::UnsupportedOperation);
                return (report, Vec::new());
            }
            DiscoveryAccess::ProvisioningRequired => {
                let token = credentials(provider).filter(|t| valid_bearer(t));
                if token.is_none() {
                    needs_setup(&mut report, provider);
                    report
                        .diagnostics
                        .push(CatalogDiagnostic::ProvisioningRequired);
                    return (report, Vec::new());
                }
                token
            }
            DiscoveryAccess::Anonymous => None,
        };

        let lane = &self.lanes[&provider];
        if token.is_none() {
            if let Some((items, diagnostics)) = self.cache_get(provider, operation, query) {
                report.item_count = items.len();
                report.diagnostics = diagnostics;
                return (report, items);
            }
        }
        let Ok(_guard) = lane.in_flight.try_lock() else {
            report.diagnostics.push(CatalogDiagnostic::ProviderBusy);
            return (report, Vec::new());
        };
        let mut items = Vec::new();
        let mut seen_items = HashSet::new();
        let mut visited = HashSet::new();
        let mut requested = None;
        let mut cacheable = token.is_none();
        for index in 0..MAX_PAGES {
            let rate_result = lane
                .rate
                .lock()
                .expect("catalog rate lock poisoned")
                .try_request(provider, Instant::now());
            if let Err(diagnostic) = rate_result {
                report.diagnostics.push(diagnostic);
                cacheable = false;
                break;
            }
            let request = make_request(
                provider,
                operation,
                query,
                requested.as_ref(),
                token.as_deref(),
            );
            let response = match self.transport.get(request).await {
                Ok(response) => response,
                Err(error) => {
                    report.diagnostics.push(error);
                    cacheable = false;
                    break;
                }
            };
            let retry_seconds = response
                .retry_after
                .as_deref()
                .filter(|h| h.len() <= 64)
                .and_then(|header| parse_retry_after(header, SystemTime::now()));
            if response.status == 429 || (response.status == 503 && retry_seconds.is_some()) {
                lane.rate
                    .lock()
                    .expect("catalog rate lock poisoned")
                    .cooldown = Some((
                    Instant::now(),
                    Duration::from_secs(retry_seconds.unwrap_or(60)),
                ));
            }
            let retry_header = retry_seconds.map(|n| n.to_string());
            let mut page = if response.body.len() <= MAX_CATALOG_BODY_BYTES {
                normalize_response(
                    provider,
                    operation,
                    requested.as_ref(),
                    DiscoveryResponse {
                        status: response.status,
                        retry_after: retry_header.as_deref(),
                        body: &response.body,
                    },
                )
            } else {
                crate::catalog::CatalogPage::with_diagnostic(CatalogDiagnostic::ResponseTooLarge)
            };
            // Refuse metadata that echoes an authentication token. Check normalized
            // strings too, so JSON escapes cannot defeat the check.
            if token.as_ref().is_some_and(|secret| {
                page.items.iter().any(|item| {
                    [&item.external_id, &item.name]
                        .into_iter()
                        .chain(item.description.iter())
                        .chain(item.version.iter())
                        .chain(item.catalog_url.iter())
                        .any(|value| value.contains(secret))
                }) || page.next_page.as_ref().is_some_and(|page| match page {
                    PageToken::Cursor {
                        cursor,
                    } => cursor.contains(secret),
                    _ => false,
                })
            }) {
                report.diagnostics.push(CatalogDiagnostic::InvalidResponse);
                break;
            }
            if page
                .diagnostics
                .contains(&CatalogDiagnostic::ProvisioningRequired)
            {
                needs_setup(&mut report, provider);
            }
            if page
                .diagnostics
                .iter()
                .any(|d| !matches!(d, CatalogDiagnostic::SkippedRows { .. }))
            {
                cacheable = false;
            }
            report.diagnostics.append(&mut page.diagnostics);
            let mut capped = false;
            for item in page.items {
                if seen_items.insert(item.external_id.clone()) {
                    if items.len() == MAX_ITEMS_PER_PROVIDER {
                        capped = true;
                        break;
                    }
                    items.push(item);
                }
            }
            if page
                .next_page
                .as_ref()
                .is_some_and(|next| !visited.insert(next.clone()))
            {
                report
                    .diagnostics
                    .push(CatalogDiagnostic::InvalidPagination);
                cacheable = false;
                break;
            }
            if capped
                || (page.next_page.is_some()
                    && (index + 1 == MAX_PAGES || items.len() == MAX_ITEMS_PER_PROVIDER))
            {
                report.diagnostics.push(CatalogDiagnostic::PaginationLimit);
                break;
            }
            let Some(next) = page.next_page else { break };
            requested = Some(next);
        }
        if cacheable {
            self.cache_put(provider, operation, query, &items, &report.diagnostics);
        }
        report.item_count = items.len();
        (report, items)
    }

    /// Resolve an exact opaque search ID without sending it or its query upstream.
    /// Authenticated responses are intentionally not part of the shared cache.
    pub fn exact_candidate(&self, config: &CatalogConfig, id: &str) -> Option<CatalogHit> {
        let matches = |source: &str, item: &CatalogItem| {
            let hit = CatalogHit {
                source_id: source.to_owned(),
                item: item.clone(),
            };
            (crate::search::SearchCandidate::catalog(&hit)
                .candidate_key()
                .as_str()
                == id)
                .then_some(hit)
        };
        for source in config.custom.iter().filter(|source| source.enabled) {
            if let Some(hit) = source
                .items
                .iter()
                .find_map(|item| matches(&source.id, item))
            {
                return Some(hit);
            }
        }
        let provider = CatalogProvider::OpenAiPlugins;
        if config.is_enabled(provider) {
            if let Some(hit) = config::openai_snapshot()
                .iter()
                .find_map(|item| matches(provider_info(provider).id, item))
            {
                return Some(hit);
            }
        }
        let mut cache = self.cache.lock().expect("catalog cache lock poisoned");
        cache.retain(|(_, entry)| entry.inserted.elapsed() < CACHE_TTL);
        cache
            .iter()
            .rev()
            .filter(|(key, _)| config.is_enabled(key.provider))
            .find_map(|(key, entry)| {
                entry
                    .items
                    .iter()
                    .find_map(|item| matches(provider_info(key.provider).id, item))
            })
    }

    fn cache_get(
        &self,
        provider: CatalogProvider,
        operation: CatalogOperation,
        query: &str,
    ) -> Option<(Vec<CatalogItem>, Vec<CatalogDiagnostic>)> {
        let mut cache = self.cache.lock().expect("catalog cache lock poisoned");
        cache.retain(|(_, entry)| entry.inserted.elapsed() < CACHE_TTL);
        let i = cache.iter().position(|(key, _)| {
            key.provider == provider && key.operation == operation && key.query == query
        })?;
        let (key, entry) = cache.remove(i)?;
        let result = (entry.items.clone(), entry.diagnostics.clone());
        cache.push_back((key, entry));
        Some(result)
    }

    fn cache_put(
        &self,
        provider: CatalogProvider,
        operation: CatalogOperation,
        query: &str,
        items: &[CatalogItem],
        diagnostics: &[CatalogDiagnostic],
    ) {
        let mut cache = self.cache.lock().expect("catalog cache lock poisoned");
        cache.retain(|(key, _)| {
            !(key.provider == provider && key.operation == operation && key.query == query)
        });
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.pop_front();
        }
        cache.push_back((
            CacheKey {
                provider,
                operation,
                query: query.to_owned(),
            },
            Cached {
                inserted: Instant::now(),
                items: items.to_vec(),
                diagnostics: diagnostics.to_vec(),
            },
        ));
    }
}

fn needs_setup(report: &mut CatalogProviderReport, provider: CatalogProvider) {
    report.state = ProviderState::SetupRequired;
    report.reason = Some(match provider {
        CatalogProvider::SkillsSh => "Configure a current authorized Vercel project OIDC token (REFACT_SKILLS_SH_OIDC_TOKEN).",
        CatalogProvider::Smithery => "Configure a Smithery API key (REFACT_SMITHERY_API_KEY).",
        _ => "Provider authentication is required.",
    });
}

fn filter_local(
    report: &mut CatalogProviderReport,
    items: &[CatalogItem],
    query: &str,
) -> Vec<CatalogItem> {
    let q = query.to_lowercase();
    let mut matches = items.iter().filter(|item| {
        q.is_empty()
            || item.name.to_lowercase().contains(&q)
            || item.external_id.to_lowercase().contains(&q)
            || item
                .description
                .as_ref()
                .is_some_and(|d| d.to_lowercase().contains(&q))
    });
    let items: Vec<_> = matches
        .by_ref()
        .take(MAX_ITEMS_PER_PROVIDER)
        .cloned()
        .collect();
    if matches.next().is_some() {
        report.diagnostics.push(CatalogDiagnostic::PaginationLimit);
    }
    report.item_count = items.len();
    items
}

fn valid_bearer(token: &str) -> bool {
    token.len() <= 8192
        && !token.is_empty()
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
        })
}

fn parse_retry_after(header: &str, now: SystemTime) -> Option<u64> {
    let value = header.trim_matches([' ', '\t']);
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok();
    }
    let remaining = httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .unwrap_or_default();
    Some(
        remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() > 0)),
    )
}

impl RateBudget {
    fn try_request(
        &mut self,
        provider: CatalogProvider,
        now: Instant,
    ) -> Result<(), CatalogDiagnostic> {
        if let Some((start, duration)) = self.cooldown {
            if let Some(remaining) = duration
                .checked_sub(now.duration_since(start))
                .filter(|d| !d.is_zero())
            {
                return Err(CatalogDiagnostic::RateLimited {
                    retry_after_seconds: Some(
                        remaining
                            .as_secs()
                            .saturating_add(u64::from(remaining.subsec_nanos() > 0)),
                    ),
                });
            }
            self.cooldown = None;
        }
        let skillsmp = provider == CatalogProvider::SkillsMp;
        let longest = if skillsmp { DAY } else { SHORT_WINDOW };
        self.attempts.retain(|t| now.duration_since(*t) < longest);
        let recent = self
            .attempts
            .iter()
            .rev()
            .take_while(|t| now.duration_since(**t) < SHORT_WINDOW)
            .count();
        if recent >= if skillsmp { 10 } else { 12 } || (skillsmp && self.attempts.len() >= 50) {
            return Err(CatalogDiagnostic::RateBudgetExhausted);
        }
        self.attempts.push_back(now);
        Ok(())
    }
}

fn group_hits(hits: Vec<CatalogHit>) -> Vec<CatalogGroup> {
    let mut indices = HashMap::new();
    let mut groups: Vec<CatalogGroup> = Vec::new();
    for hit in hits {
        if let Some(candidate) = hit.item.resolution.as_ref() {
            let key = canonical_locator(candidate);
            if let Some(&i) = indices.get(&key) {
                let group: &mut CatalogGroup = &mut groups[i];
                group.alternatives.push(hit);
                continue;
            }
            indices.insert(key, groups.len());
        }
        groups.push(CatalogGroup {
            primary: hit,
            alternatives: Vec::new(),
        });
    }
    groups
}

fn canonical_locator(candidate: &ResolutionCandidate) -> ResolutionCandidate {
    use ResolutionCandidate::*;
    let url = match candidate {
        GitTreeSkill {
            repository,
            commit,
            path,
        } => format!("{repository}/tree/{commit}/{path}"),
        GitHubSkillUrl {
            url,
        } => url.clone(),
        ClawHubVersion {
            ..
        } => return candidate.clone(),
    };
    let Some(path) = url.strip_prefix("https://github.com/") else {
        return candidate.clone();
    };
    let Some((owner, rest)) = path.split_once('/') else {
        return candidate.clone();
    };
    let Some((repo, rest)) = rest.split_once('/') else {
        return candidate.clone();
    };
    // GitHub owner/repository names are case-insensitive. Ref and path are not.
    GitHubSkillUrl {
        url: format!(
            "https://github.com/{}/{}/{rest}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ),
    }
}
