//! Production transport and credentials for the read-only skill catalog client.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use refact_skills::catalog::{CatalogDiagnostic, CatalogProvider, MAX_CATALOG_BODY_BYTES};
use refact_skills::catalog_service::{
    CatalogClient, CatalogConfig, CatalogHit, CatalogHttpResponse, CatalogInputError,
    CatalogRequest, CatalogResults, CatalogTransport,
};

#[derive(Debug)]
pub enum SkillCatalogError {
    Input(CatalogInputError),
    Configuration,
}

/// Shared by the Skills marketplace and in-process discovery callers. Never
/// combine these untrusted candidates with the legacy installation path.
pub async fn discover_skill_catalogs(
    config_dir: &Path,
    query: Option<&str>,
    provider: Option<&str>,
) -> Result<CatalogResults, SkillCatalogError> {
    let config = CatalogConfig::load(config_dir)
        .await
        .map_err(|_| SkillCatalogError::Configuration)?;
    client()
        .discover(&config, query, provider, credential)
        .await
        .map_err(SkillCatalogError::Input)
}

fn client() -> &'static CatalogClient<HttpTransport> {
    static CLIENT: OnceLock<CatalogClient<HttpTransport>> = OnceLock::new();
    CLIENT.get_or_init(|| CatalogClient::new(HttpTransport::new()))
}

pub async fn offline_skill_catalogs(
    config_dir: &Path,
    query: &str,
) -> Result<CatalogResults, SkillCatalogError> {
    let config = CatalogConfig::load(config_dir)
        .await
        .map_err(|_| SkillCatalogError::Configuration)?;
    client()
        .discover_offline(&config, query)
        .await
        .map_err(SkillCatalogError::Input)
}

pub async fn exact_skill_catalog_candidate(config_dir: &Path, id: &str) -> Option<CatalogHit> {
    let config = CatalogConfig::load(config_dir).await.ok()?;
    client().exact_candidate(&config, id)
}

fn credential(provider: CatalogProvider) -> Option<String> {
    let key = match provider {
        CatalogProvider::SkillsSh => "REFACT_SKILLS_SH_OIDC_TOKEN",
        CatalogProvider::Smithery => "REFACT_SMITHERY_API_KEY",
        _ => return None,
    };
    std::env::var(key).ok()
}

struct HttpTransport(Option<reqwest::Client>);

impl HttpTransport {
    fn new() -> Self {
        Self(
            reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .referer(false)
                .no_proxy()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(6))
                .user_agent("Refact-Skill-Catalog/1")
                .build()
                .ok(),
        )
    }
}

impl CatalogTransport for HttpTransport {
    async fn get(
        &self,
        request: CatalogRequest<'_>,
    ) -> Result<CatalogHttpResponse, CatalogDiagnostic> {
        use CatalogDiagnostic::{ResponseTooLarge, TransportFailure};
        // CatalogRequest can only be constructed by refact-skills' fixed-origin adapters.
        let client = self.0.as_ref().ok_or(TransportFailure)?;
        let mut get = client
            .get(request.url().clone())
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(bearer) = request.bearer() {
            get = get.bearer_auth(bearer);
        }
        let mut response = get.send().await.map_err(|_| TransportFailure)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .filter(|header| header.len() <= 64)
            .and_then(|header| header.to_str().ok())
            .map(str::to_owned);
        let mut body = Vec::new();
        if status == 200 {
            if response
                .content_length()
                .is_some_and(|n| n > MAX_CATALOG_BODY_BYTES as u64)
            {
                return Err(ResponseTooLarge);
            }
            while let Some(chunk) = response.chunk().await.map_err(|_| TransportFailure)? {
                if chunk.len() > MAX_CATALOG_BODY_BYTES - body.len() {
                    return Err(ResponseTooLarge);
                }
                body.extend_from_slice(&chunk);
            }
        }
        Ok(CatalogHttpResponse {
            status,
            retry_after,
            body,
        })
    }
}
