use std::future::Future;
use url::Url;

use crate::catalog::{CatalogDiagnostic, CatalogOperation, CatalogProvider, PageToken};

pub(super) const CATALOG_PROVIDERS: [CatalogProvider; 7] = {
    use CatalogProvider::*;
    [
        SkillsSh,
        ClawHub,
        SkillsMp,
        Smithery,
        AgentSkillsCodes,
        SkillMd,
        OpenAiPlugins,
    ]
};
const PAGE_SIZE: &str = "24";

pub(super) struct ProviderInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub url: &'static str,
}

pub(super) fn provider_info(provider: CatalogProvider) -> ProviderInfo {
    use CatalogProvider::*;
    let (id, label, url) = match provider {
        SkillsSh => ("skills-sh", "Skills.sh", "https://skills.sh"),
        ClawHub => ("clawhub", "ClawHub", "https://clawhub.ai"),
        SkillsMp => ("skillsmp", "SkillsMP", "https://skillsmp.com"),
        Smithery => ("smithery", "Smithery", "https://api.smithery.ai"),
        AgentSkillsCodes => (
            "agentskills-codes",
            "AgentSkills.codes",
            "https://agentskills.codes",
        ),
        SkillMd => ("skillmd", "SkillMD", "https://api.skillmd.com"),
        OpenAiPlugins => (
            "openai-plugins",
            "OpenAI Plugins",
            "https://github.com/openai/plugins",
        ),
        Custom => unreachable!("local manifests do not use provider endpoints"),
    };
    ProviderInfo {
        id,
        label,
        url,
    }
}

/// Request fields are read-only and intentionally not Debug or Serialize.
pub struct CatalogRequest<'a> {
    provider: CatalogProvider,
    url: Url,
    bearer: Option<&'a str>,
}

impl CatalogRequest<'_> {
    pub fn provider(&self) -> CatalogProvider {
        self.provider
    }
    pub fn url(&self) -> &Url {
        &self.url
    }
    pub fn bearer(&self) -> Option<&str> {
        self.bearer
    }
}

pub struct CatalogHttpResponse {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Vec<u8>,
}

/// Transports must use GET, refuse redirects, apply timeouts, and enforce the
/// catalog body cap while reading. Return typed errors without raw HTTP details.
pub trait CatalogTransport: Send + Sync {
    fn get(
        &self,
        request: CatalogRequest<'_>,
    ) -> impl Future<Output = Result<CatalogHttpResponse, CatalogDiagnostic>> + Send;
}

pub(super) fn make_request<'a>(
    provider: CatalogProvider,
    operation: CatalogOperation,
    query: &str,
    token: Option<&PageToken>,
    bearer: Option<&'a str>,
) -> CatalogRequest<'a> {
    use CatalogOperation::*;
    use CatalogProvider::*;
    let endpoint = match (provider, operation) {
        (SkillsSh | SkillsMp, Search) => "/api/v1/skills/search",
        (ClawHub, Search) => "/api/v1/search",
        (SkillsSh | ClawHub | AgentSkillsCodes, _) => "/api/v1/skills",
        (Smithery, _) => "/skills",
        (SkillMd, Browse) => "/v1/skills",
        (SkillMd, Search) => "/v1/search",
        (SkillsMp | OpenAiPlugins | Custom, _) => unreachable!("not an HTTP operation"),
    };
    let mut url = Url::parse(provider_info(provider).url).expect("static catalog URL");
    url.set_path(endpoint);
    let mut pairs = url.query_pairs_mut();
    if operation == Search {
        pairs.append_pair("q", query);
    }
    let first = if provider == SkillsSh { 0 } else { 1 };
    let page = match token {
        Some(PageToken::Page {
            page,
        }) => *page,
        _ => first,
    };
    let offset = match token {
        Some(PageToken::Offset {
            offset,
        }) => *offset,
        _ => 0,
    };
    match (provider, operation) {
        (SkillsSh, Browse) => {
            pairs
                .append_pair("page", &page.to_string())
                .append_pair("per_page", PAGE_SIZE);
        }
        (Smithery, _) => {
            pairs
                .append_pair("page", &page.to_string())
                .append_pair("pageSize", PAGE_SIZE);
        }
        (SkillsMp, _) => {
            pairs
                .append_pair("page", &page.to_string())
                .append_pair("limit", PAGE_SIZE);
        }
        (SkillMd, Browse) | (AgentSkillsCodes, _) => {
            pairs
                .append_pair("offset", &offset.to_string())
                .append_pair("limit", PAGE_SIZE);
        }
        (ClawHub, Browse) => {
            pairs.append_pair("limit", PAGE_SIZE);
            if let Some(PageToken::Cursor {
                cursor,
            }) = token
            {
                pairs.append_pair("cursor", cursor);
            }
        }
        _ => {
            pairs.append_pair("limit", PAGE_SIZE);
        }
    }
    drop(pairs);
    CatalogRequest {
        provider,
        url,
        bearer,
    }
}
