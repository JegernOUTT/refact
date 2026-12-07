use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{openai_codex_oauth as codex, xai_oauth_flow as xai};

const CODEX_BASE: &str = "https://auth.openai.com";
const XAI_BASE: &str = "https://auth.x.ai";
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy)]
pub enum DeviceProvider {
    Codex,
    Xai,
}

pub enum DeviceFailure {
    Expired,
    Failed,
}

pub struct DeviceLogin {
    pub user_code: String,
    pub verification_url: String,
    provider: DeviceProvider,
    device_code: String,
    interval: Duration,
    expires: tokio::time::Instant,
    client: Client,
}

#[derive(Deserialize)]
struct CodexStart {
    device_auth_id: String,
    #[serde(alias = "usercode")]
    user_code: String,
    interval: Option<String>,
}

#[derive(Deserialize)]
struct CodexCode {
    authorization_code: String,
    code_verifier: String,
}

#[derive(Deserialize)]
struct XaiStart {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    interval: Option<u64>,
}

fn validate_xai_verification_url(raw: &str) -> Result<String, String> {
    let url = url::Url::parse(raw).map_err(|_| "Invalid xAI verification URL")?;
    if url.scheme() != "https"
        || !matches!(url.host_str(), Some("accounts.x.ai" | "auth.x.ai"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err("Invalid xAI verification URL".into());
    }
    Ok(url.to_string())
}

impl DeviceLogin {
    pub async fn start(provider: DeviceProvider) -> Result<Self, String> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| "Could not create the device sign-in client")?;
        let request = match provider {
            DeviceProvider::Codex => client
                .post(format!("{CODEX_BASE}/api/accounts/deviceauth/usercode"))
                .json(&json!({"client_id": codex::CLIENT_ID})),
            DeviceProvider::Xai => client
                .post(format!("{XAI_BASE}/oauth2/device/code"))
                .form(&[("client_id", xai::CLIENT_ID), ("scope", xai::SCOPE)]),
        };
        let response = request
            .send()
            .await
            .map_err(|_| "Device sign-in request failed")?;
        if !response.status().is_success() {
            return Err(format!(
                "Provider did not start device sign-in ({})",
                response.status()
            ));
        }
        let (device_code, user_code, verification_url, ttl, interval) = match provider {
            DeviceProvider::Codex => {
                let code: CodexStart = response
                    .json()
                    .await
                    .map_err(|_| "Invalid Codex device response")?;
                let interval = code
                    .interval
                    .as_deref()
                    .map(str::trim)
                    .map(str::parse)
                    .transpose()
                    .map_err(|_| "Invalid Codex polling interval")?
                    .unwrap_or(5);
                (
                    code.device_auth_id,
                    code.user_code,
                    format!("{CODEX_BASE}/codex/device"),
                    900,
                    interval,
                )
            }
            DeviceProvider::Xai => {
                let code: XaiStart = response
                    .json()
                    .await
                    .map_err(|_| "Invalid xAI device response")?;
                let verification_url = validate_xai_verification_url(&code.verification_uri)?;
                (
                    code.device_code,
                    code.user_code,
                    verification_url,
                    code.expires_in,
                    code.interval.unwrap_or(5),
                )
            }
        };
        if device_code.trim().is_empty()
            || user_code.trim().is_empty()
            || ttl == 0
            || interval > ttl
        {
            return Err("Invalid device authorization response".into());
        }
        Ok(Self {
            user_code,
            verification_url,
            provider,
            device_code,
            interval: Duration::from_secs(interval.max(1)),
            expires: tokio::time::Instant::now() + Duration::from_secs(ttl.min(1800)),
            client,
        })
    }

    pub async fn complete(self) -> Result<Value, DeviceFailure> {
        tokio::time::timeout_at(self.expires, self.poll())
            .await
            .unwrap_or(Err(DeviceFailure::Expired))
    }

    async fn poll(&self) -> Result<Value, DeviceFailure> {
        let mut interval = self.interval;
        loop {
            tokio::time::sleep(interval).await;
            let request = match self.provider {
                DeviceProvider::Codex => self
                    .client
                    .post(format!("{CODEX_BASE}/api/accounts/deviceauth/token"))
                    .json(
                        &json!({"device_auth_id": self.device_code, "user_code": self.user_code}),
                    ),
                DeviceProvider::Xai => {
                    self.client.post(format!("{XAI_BASE}/oauth2/token")).form(&[
                        ("client_id", xai::CLIENT_ID),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("device_code", self.device_code.as_str()),
                    ])
                }
            };
            let response = request.send().await.map_err(|_| DeviceFailure::Failed)?;
            if response.status().is_success() {
                return match self.provider {
                    DeviceProvider::Codex => {
                        let code: CodexCode =
                            response.json().await.map_err(|_| DeviceFailure::Failed)?;
                        let tokens = codex::exchange_authorization_code(
                            &self.client,
                            &code.authorization_code,
                            &format!("{CODEX_BASE}/deviceauth/callback"),
                            &code.code_verifier,
                        )
                        .await
                        .map_err(|_| DeviceFailure::Failed)?;
                        if tokens.access_token.trim().is_empty() {
                            return Err(DeviceFailure::Failed);
                        }
                        serde_json::to_value(tokens).map_err(|_| DeviceFailure::Failed)
                    }
                    DeviceProvider::Xai => {
                        let wire: xai::TokenResponse =
                            response.json().await.map_err(|_| DeviceFailure::Failed)?;
                        if wire.access_token.trim().is_empty() {
                            return Err(DeviceFailure::Failed);
                        }
                        let expires_at = xai::token_expiry(&wire.access_token, wire.expires_in);
                        serde_json::to_value(xai::OAuthTokens {
                            access_token: wire.access_token,
                            refresh_token: wire.refresh_token,
                            expires_at,
                        })
                        .map_err(|_| DeviceFailure::Failed)
                    }
                };
            }
            match self.provider {
                DeviceProvider::Codex
                    if matches!(
                        response.status(),
                        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
                    ) =>
                {
                    continue
                }
                DeviceProvider::Xai if response.status().is_client_error() => {
                    let error: XaiPollError =
                        response.json().await.map_err(|_| DeviceFailure::Failed)?;
                    match error.error.as_str() {
                        "authorization_pending" => continue,
                        "slow_down" => {
                            interval += Duration::from_secs(5);
                            continue;
                        }
                        "expired_token" => return Err(DeviceFailure::Expired),
                        _ => return Err(DeviceFailure::Failed),
                    }
                }
                _ => return Err(DeviceFailure::Failed),
            }
        }
    }
}

#[derive(Deserialize)]
struct XaiPollError {
    error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xai_verification_url_must_be_on_the_provider() {
        assert!(validate_xai_verification_url("https://accounts.x.ai/activate").is_ok());
        for invalid in [
            "http://accounts.x.ai/activate",
            "https://accounts.x.ai.example/",
            "https://user@accounts.x.ai/",
            "https://accounts.x.ai:5432/",
        ] {
            assert!(validate_xai_verification_url(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn codex_accepts_upstream_usercode_field() {
        let response: CodexStart = serde_json::from_value(
            json!({"device_auth_id":"id", "usercode":"test", "interval":"5"}),
        )
        .unwrap();
        assert_eq!(response.user_code, "test");
        assert_eq!(response.interval.as_deref(), Some("5"));
    }
}
