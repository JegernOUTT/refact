use super::{
    gateway_oauth::{read_json_bounded, redacted_failure},
    native_discovery::{self, Discovery},
};
use oauth2::{CsrfToken, PkceCodeChallenge};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
    pub scope: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ClientCredentials {
    pub client_id: String,
    pub client_secret: Option<String>,
}

pub(super) async fn register(
    discovery: &Discovery,
    redirect_uri: &str,
    scopes: &[String],
) -> Result<ClientCredentials, String> {
    let endpoint = discovery.metadata.registration_endpoint.as_deref().ok_or(
        "The authorization server does not advertise dynamic client registration. Configure oauth2_client_id or a supported oauth2_client_metadata_url."
    )?;
    let mut body = serde_json::json!({
        "client_name": "Refact",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none"
    });
    if !scopes.is_empty() {
        body["scope"] = serde_json::Value::String(scopes.join(" "));
    }
    let response = native_discovery::client()?
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|_| "MCP OAuth client registration request failed".to_string())?;
    if !response.status().is_success() {
        return Err(redacted_failure("MCP OAuth client registration", response).await);
    }
    let mut credentials: ClientCredentials = read_json_bounded(response).await?;
    if credentials.client_id.is_empty() {
        return Err("MCP OAuth registration response is missing a client ID".into());
    }
    credentials.client_secret = credentials
        .client_secret
        .filter(|secret| !secret.is_empty());
    Ok(credentials)
}

pub(super) fn authorization_url(
    discovery: &Discovery,
    client_id: &str,
    redirect_uri: &str,
    scopes: &[String],
) -> Result<(String, String, String), String> {
    if discovery
        .metadata
        .response_types_supported
        .as_ref()
        .is_some_and(|types| !types.iter().any(|t| t == "code"))
    {
        return Err(
            "The MCP authorization server does not support authorization code sign-in".into(),
        );
    }
    if discovery
        .metadata
        .code_challenge_methods_supported
        .as_ref()
        .is_some_and(|methods| !methods.iter().any(|m| m == "S256"))
    {
        return Err("The MCP authorization server does not support S256 PKCE".into());
    }
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let state = CsrfToken::new_random();
    let mut url = url::Url::parse(&discovery.metadata.authorization_endpoint)
        .map_err(|_| "Invalid MCP OAuth authorization endpoint".to_string())?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state.secret())
            .append_pair("code_challenge", challenge.as_str())
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", discovery.resource.as_str());
        if !scopes.is_empty() {
            query.append_pair("scope", &scopes.join(" "));
        }
    }
    Ok((url.to_string(), state.into_secret(), verifier.into_secret()))
}

fn form_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

pub(super) async fn token_request<'a>(
    discovery: &'a Discovery,
    credentials: &'a ClientCredentials,
    mut form: Vec<(&'a str, &'a str)>,
    operation: &str,
) -> Result<TokenResponse, String> {
    form.push(("resource", discovery.resource.as_str()));
    let mut request = native_discovery::client()?.post(&discovery.metadata.token_endpoint);
    if let Some(secret) = &credentials.client_secret {
        let methods = discovery
            .metadata
            .additional_fields
            .get("token_endpoint_auth_methods_supported")
            .and_then(|v| v.as_array());
        if methods.is_some_and(|methods| {
            methods
                .iter()
                .any(|m| m.as_str() == Some("client_secret_post"))
                && !methods
                    .iter()
                    .any(|m| m.as_str() == Some("client_secret_basic"))
        }) {
            form.push(("client_id", &credentials.client_id));
            form.push(("client_secret", secret));
        } else {
            request = request.basic_auth(
                form_encode(&credentials.client_id),
                Some(form_encode(secret)),
            );
        }
    } else {
        form.push(("client_id", &credentials.client_id));
    }
    let response = request
        .form(&form)
        .send()
        .await
        .map_err(|_| format!("{operation} request failed"))?;
    if !response.status().is_success() {
        return Err(redacted_failure(operation, response).await);
    }
    let token: TokenResponse = read_json_bounded(response).await?;
    if token.access_token.is_empty()
        || reqwest::header::HeaderValue::from_str(&token.access_token).is_err()
    {
        return Err(format!("{operation} returned an invalid access token"));
    }
    Ok(token)
}
