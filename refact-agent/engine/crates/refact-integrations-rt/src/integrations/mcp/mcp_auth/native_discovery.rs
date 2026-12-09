use super::{gateway_oauth::read_json_bounded, WwwAuthenticateInfo};
use rmcp::transport::auth::AuthorizationMetadata;
use serde::Deserialize;
use std::time::Duration;
use url::{Host, Url};

#[derive(Deserialize)]
struct ProtectedResourceMetadata {
    resource: String,
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

pub(super) struct Discovery {
    pub resource: Url,
    pub resource_metadata_url: Option<String>,
    pub issuer: String,
    pub metadata: AuthorizationMetadata,
    pub(super) resource_scopes: Vec<String>,
}

impl Discovery {
    pub fn suggested_scopes(&self) -> Vec<String> {
        if self.resource_scopes.is_empty() {
            self.metadata.scopes_supported.clone().unwrap_or_default()
        } else {
            self.resource_scopes.clone()
        }
    }

    pub fn supports(&self, field: &str) -> bool {
        self.metadata
            .additional_fields
            .get(field)
            .and_then(|v| v.as_bool())
            == Some(true)
    }
}

pub(super) fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "Could not build the MCP OAuth HTTP client".to_string())
}

fn validated_url(input: &str, description: &str, allow_loopback_http: bool) -> Result<Url, String> {
    let parsed = Url::parse(input).map_err(|_| format!("Invalid {description} URL"))?;
    let loopback = match parsed.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || !(parsed.scheme() == "https"
            || (allow_loopback_http && parsed.scheme() == "http" && loopback))
    {
        return Err(format!("Invalid or insecure {description} URL"));
    }
    Ok(parsed)
}

pub(super) fn https_client_metadata_url(input: &str) -> Result<&str, String> {
    let parsed = validated_url(input, "oauth2_client_metadata_url", false)?;
    if parsed.path() == "/" {
        return Err("oauth2_client_metadata_url must include a document path".into());
    }
    Ok(input)
}

pub(super) fn bearer_challenge(
    challenge: Option<&WwwAuthenticateInfo>,
) -> Option<&WwwAuthenticateInfo> {
    challenge.filter(|c| c.scheme.eq_ignore_ascii_case("bearer"))
}

pub(super) fn challenge_scopes(challenge: Option<&WwwAuthenticateInfo>) -> Vec<String> {
    bearer_challenge(challenge)
        .and_then(|c| c.scope.as_deref())
        .map(|scope| scope.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

fn at_path(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    url.set_path(path);
    url.set_query(None);
    url
}

async fn fetch<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: Url,
    description: &str,
) -> Result<Option<T>, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| format!("MCP OAuth {description} request failed"))?;
    if matches!(response.status().as_u16(), 404 | 405) {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!(
            "MCP OAuth {description} returned HTTP {}",
            response.status().as_u16()
        ));
    }
    read_json_bounded(response)
        .await
        .map(Some)
        .map_err(|e| format!("MCP OAuth {description}: {e}"))
}

async fn discover_issuer(
    client: &reqwest::Client,
    advertised_issuer: &str,
    exact_issuer: bool,
) -> Result<Option<AuthorizationMetadata>, String> {
    let issuer = validated_url(advertised_issuer, "authorization server issuer", true)?;
    if issuer.query().is_some() {
        return Err("Authorization server issuer must not contain a query".into());
    }
    let suffix = if issuer.path() == "/" {
        ""
    } else {
        issuer.path()
    };
    let candidates = [
        format!("/.well-known/oauth-authorization-server{suffix}"),
        format!("/.well-known/openid-configuration{suffix}"),
        format!(
            "{}/.well-known/openid-configuration",
            suffix.trim_end_matches('/')
        ),
    ];
    let mut last_error = None;
    for (index, path) in candidates.iter().enumerate() {
        if candidates[..index].contains(path) {
            continue;
        }
        let metadata: AuthorizationMetadata = match fetch(
            client,
            at_path(&issuer, path),
            "authorization server metadata",
        )
        .await
        {
            Ok(Some(metadata)) => metadata,
            Ok(None) => continue,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let claimed = metadata
            .issuer
            .as_deref()
            .ok_or("Authorization server metadata is missing its issuer")?;
        if (exact_issuer && claimed != advertised_issuer)
            || validated_url(claimed, "authorization server issuer", true)? != issuer
        {
            return Err(
                "Authorization server metadata issuer does not match the discovered issuer".into(),
            );
        }
        validated_url(
            &metadata.authorization_endpoint,
            "authorization endpoint",
            true,
        )?;
        validated_url(&metadata.token_endpoint, "token endpoint", true)?;
        if let Some(endpoint) = &metadata.registration_endpoint {
            validated_url(endpoint, "registration endpoint", true)?;
        }
        return Ok(Some(metadata));
    }
    last_error.map_or(Ok(None), Err)
}

pub(super) async fn discover(
    mcp_url: &str,
    challenge_url: Option<&str>,
    bound_issuer: Option<&str>,
) -> Result<Discovery, String> {
    let resource = validated_url(mcp_url, "MCP resource", true)?;
    let client = client()?;
    let path = resource.path().trim_end_matches('/');
    let routes = match challenge_url {
        Some(advertised) => vec![validated_url(
            advertised,
            "protected resource metadata",
            true,
        )?],
        None if path.is_empty() => {
            vec![at_path(&resource, "/.well-known/oauth-protected-resource")]
        }
        None => vec![
            at_path(
                &resource,
                &format!("/.well-known/oauth-protected-resource{path}"),
            ),
            at_path(&resource, "/.well-known/oauth-protected-resource"),
        ],
    };
    for route in routes {
        let prm: ProtectedResourceMetadata =
            match fetch(&client, route.clone(), "protected resource metadata").await {
                Ok(Some(prm)) => prm,
                Ok(None) => continue,
                Err(error) if challenge_url.is_some() => return Err(error),
                Err(_) => continue,
            };
        if validated_url(&prm.resource, "protected resource", true)? != resource {
            return Err(
                "Protected resource metadata does not match the configured MCP resource".into(),
            );
        }
        let mut last_error = None;
        for issuer in prm
            .authorization_servers
            .iter()
            .filter(|issuer| bound_issuer.is_none_or(|bound| issuer.as_str() == bound))
        {
            match discover_issuer(&client, issuer, true).await {
                Ok(Some(metadata)) => {
                    return Ok(Discovery {
                        resource,
                        resource_metadata_url: Some(route.to_string()),
                        issuer: issuer.clone(),
                        metadata,
                        resource_scopes: prm.scopes_supported,
                    });
                }
                Ok(None) => {}
                Err(error) => last_error = Some(error),
            }
        }
        return Err(last_error.unwrap_or_else(|| if bound_issuer.is_some() {
            "Protected resource no longer advertises the stored OAuth issuer; re-authentication required".into()
        } else {
            "Protected resource did not advertise a discoverable authorization server".into()
        }));
    }
    if challenge_url.is_some() {
        return Err("The advertised MCP protected resource metadata was not found".into());
    }

    let mut last_error = None;
    let candidates = [at_path(&resource, resource.path()), at_path(&resource, "/")];
    for (index, candidate) in candidates.iter().enumerate() {
        if candidates[..index].contains(candidate) {
            continue;
        }
        match discover_issuer(&client, candidate.as_str(), false).await {
            Ok(Some(metadata)) => {
                let issuer = metadata.issuer.clone().expect("metadata issuer validated");
                if bound_issuer.is_some_and(|bound| bound != issuer) {
                    return Err("Stored OAuth issuer does not match the MCP authorization server; re-authentication required".into());
                }
                return Ok(Discovery {
                    resource,
                    resource_metadata_url: None,
                    issuer,
                    metadata,
                    resource_scopes: vec![],
                });
            }
            Ok(None) => {}
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| "No MCP OAuth authorization server metadata found".into()))
}
