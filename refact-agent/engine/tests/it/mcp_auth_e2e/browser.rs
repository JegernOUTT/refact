use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use url::Url;

use super::fixture::{method, rpc_reply, SseStreams, Transport};
use super::{loopback_listener, sleep, Duration, Engine, HttpServer, Instant, WAIT};

const CIMD_ID: &str = "https://client-metadata.invalid/refact.json";
const PREREG_ID: &str = "fixture-preregistered-client";
const DCR_ID: &str = "fixture-dynamic-client";
const READ: &str = "mcp.read";
const WRITE: &str = "mcp.read mcp.write";
const GATEWAY_KEY: &str = "fixture-litellm-api-key";
const MANAGED_PATH: &str = "/Fixture/mcp";
type Fields = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Client {
    Dynamic,
    Managed,
    Preregistered,
    MetadataDocument,
}

impl Client {
    fn id(self) -> &'static str {
        match self {
            Self::Dynamic | Self::Managed => DCR_ID,
            Self::Preregistered => PREREG_ID,
            Self::MetadataDocument => CIMD_ID,
        }
    }

    fn settings(self) -> Value {
        match self {
            Self::Dynamic | Self::Managed => json!({}),
            Self::Preregistered => json!({"oauth2_client_id": PREREG_ID}),
            Self::MetadataDocument => json!({"oauth2_client_metadata_url": CIMD_ID}),
        }
    }
}

#[derive(Default)]
struct Transcript {
    registrations: Vec<Value>,
    authorizations: Vec<Fields>,
    grants: Vec<Fields>,
    pending_codes: BTreeMap<String, Fields>,
    issued_tokens: BTreeMap<String, (String, Instant)>,
    refresh_tokens: BTreeMap<String, String>,
    streams: SseStreams,
    accepted_sse_gets: usize,
    denied_calls: usize,
    accepted_calls: Vec<String>,
    requires_write: bool,
    exchange_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[derive(Clone)]
struct Issuer {
    base: String,
    callback: String,
    client: Client,
    mismatch: bool,
    transport: Transport,
    rotate: bool,
    transcript: Arc<Mutex<Transcript>>,
}

impl Issuer {
    fn resource_path(&self) -> &str {
        if self.client == Client::Managed {
            MANAGED_PATH
        } else {
            self.transport.path()
        }
    }

    fn resource(&self) -> String {
        format!("{}{}", self.base, self.resource_path())
    }

    fn metadata_url(&self) -> String {
        format!(
            "{}/.well-known/oauth-protected-resource{}",
            self.base,
            self.resource_path()
        )
    }

    fn start(
        engine: &Engine,
        hosted_callback: Option<&str>,
        client: Client,
        mismatch: bool,
        transport: Transport,
        rotate: bool,
    ) -> (HttpServer, Self) {
        let listener = loopback_listener();
        let issuer = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            callback: hosted_callback
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{}/v1/mcp/oauth/callback", engine.server.base)),
            client,
            mismatch,
            transport,
            rotate,
            transcript: Arc::default(),
        };
        let router = match transport {
            Transport::Http => Router::new().route(issuer.resource_path(), post(mcp)),
            Transport::Sse => Router::new()
                .route(transport.path(), get(open_sse))
                .route("/messages/:id", post(sse_message)),
        }
        .route(
            &format!(
                "/.well-known/oauth-protected-resource{}",
                issuer.resource_path()
            ),
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(issuer_metadata),
        )
        .route("/register", post(register))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route("/v1/mcp/server", get(gateway_inventory))
        .route("/v1/mcp/server/health", get(gateway_empty))
        .route(
            "/v1/mcp/server/:id/oauth-user-credential/status",
            get(gateway_empty),
        )
        .route("/v1/mcp/server/:id/user-env-vars", get(gateway_empty))
        .route("/v1/models", get(gateway_models))
        .with_state(issuer.clone());
        (HttpServer::start(router, listener), issuer)
    }

    async fn configure(&self, engine: &Engine) -> String {
        let config = engine.config(self.transport.config_name());
        let mut settings = self.client.settings();
        settings["url"] = json!(self.resource());
        settings["auth_type"] = json!("oauth2_pkce");
        settings["oauth2_scopes"] = json!(READ);
        engine.save(&config, settings).await;
        engine.wait_for_admitted(&config).await;
        config
    }

    async fn login(&self, engine: &Engine, config: &str, expected_scope: &str) {
        let mut request = json!({"config_path": config});
        if self.client == Client::Managed {
            request["scopes"] = json!([expected_scope]);
        }
        let response = engine.post("/v1/mcp/oauth/start", request).await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "OAuth start failed: {body}"
        );
        let start: Value = serde_json::from_str(&body).unwrap();
        assert!(!start["session_id"].as_str().unwrap().is_empty());
        let url = Url::parse(start["authorize_url"].as_str().unwrap()).unwrap();
        assert_eq!(url.origin().ascii_serialization(), self.base);
        assert_eq!(url.path(), "/authorize");
        let query: Fields = url.query_pairs().into_owned().collect();
        assert_eq!(query["scope"], expected_scope);

        let response = engine.client.get(url).send().await.unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::FOUND,
            "issuer rejected authorize URL: {}",
            response.text().await.unwrap()
        );
        let redirect = Url::parse(
            response.headers()[reqwest::header::LOCATION]
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let mut callback = redirect.clone();
        callback.set_query(None);
        assert_eq!(callback.as_str(), self.callback);
        let mut worker_callback = Url::parse(&engine.server.base).unwrap();
        worker_callback.set_path(redirect.path());
        worker_callback.set_query(redirect.query());
        let response = engine.client.get(worker_callback).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.text().await.unwrap();
        assert!(
            body.contains("Authentication Successful"),
            "OAuth callback failed: {body}"
        );
        if self.client != Client::Managed {
            assert_private_credentials(config).await;
        }
    }
}

async fn assert_private_credentials(config: &str) {
    let yaml = tokio::fs::read_to_string(config).await.unwrap();
    let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
    assert!(
        parsed.get("oauth_tokens").is_none(),
        "integration YAML must not contain an OAuth credential record"
    );
    assert!(
        !yaml.contains("fixture-user-token-"),
        "integration YAML contains an access token"
    );
    assert!(
        !yaml.contains("fixture-refresh-"),
        "integration YAML contains a refresh token"
    );
}

fn is(fields: &Fields, name: &str, expected: &str) -> bool {
    fields.get(name).is_some_and(|actual| actual == expected)
}

async fn resource_metadata(State(issuer): State<Issuer>, headers: HeaderMap) -> Response {
    if !gateway_key_matches(&issuer, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    Json(
        json!({"resource": issuer.resource(), "authorization_servers": [issuer.base], "scopes_supported": [READ, "mcp.write"]}),
    ).into_response()
}

async fn issuer_metadata(State(issuer): State<Issuer>, headers: HeaderMap) -> Response {
    if !gateway_key_matches(&issuer, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    Json(json!({
        "issuer": if issuer.mismatch { format!("{}/wrong-issuer", issuer.base) } else { issuer.base.clone() },
        "authorization_endpoint": format!("{}/authorize", issuer.base),
        "token_endpoint": format!("{}/token", issuer.base),
        "registration_endpoint": format!("{}/register", issuer.base),
        "response_types_supported": ["code"], "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"], "code_challenge_methods_supported": ["S256"],
        "scopes_supported": [READ, "mcp.write"], "client_id_metadata_document_supported": true,
    })).into_response()
}

async fn register(
    State(issuer): State<Issuer>,
    headers: HeaderMap,
    Json(params): Json<Value>,
) -> Response {
    if !gateway_key_matches(&issuer, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut transcript = issuer.transcript.lock().unwrap();
    transcript.registrations.push(params.clone());
    if !matches!(issuer.client, Client::Dynamic | Client::Managed)
        || params["redirect_uris"] != json!([issuer.callback])
        || params["token_endpoint_auth_method"] != "none"
    {
        return (StatusCode::BAD_REQUEST, "unexpected DCR request").into_response();
    }
    let mut response = params;
    response["client_id"] = json!(DCR_ID);
    (StatusCode::CREATED, Json(response)).into_response()
}

async fn authorize(
    State(issuer): State<Issuer>,
    headers: HeaderMap,
    Query(query): Query<Fields>,
) -> Response {
    if headers.contains_key("x-litellm-api-key") || headers.contains_key(header::AUTHORIZATION) {
        return (
            StatusCode::BAD_REQUEST,
            "browser authorization received a private credential",
        )
            .into_response();
    }
    let mut transcript = issuer.transcript.lock().unwrap();
    let scope = if transcript.requires_write {
        WRITE
    } else {
        READ
    };
    if !is(&query, "response_type", "code")
        || !is(&query, "client_id", issuer.client.id())
        || !is(&query, "resource", &issuer.resource())
        || !is(&query, "redirect_uri", &issuer.callback)
        || !is(&query, "scope", scope)
        || !is(&query, "code_challenge_method", "S256")
        || !query
            .get("code_challenge")
            .is_some_and(|value| value.len() == 43)
        || !query.get("state").is_some_and(|value| !value.is_empty())
        || (matches!(issuer.client, Client::Dynamic | Client::Managed)
            && transcript.registrations.len() != 1)
    {
        return (StatusCode::BAD_REQUEST, "unexpected authorize parameters").into_response();
    }
    let code = format!("fixture-code-{}", transcript.authorizations.len() + 1);
    transcript.authorizations.push(query.clone());
    let mut redirect = Url::parse(&issuer.callback).unwrap();
    redirect
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &query["state"]);
    transcript.pending_codes.insert(code, query);
    (
        StatusCode::FOUND,
        [(header::LOCATION, redirect.to_string())],
    )
        .into_response()
}

async fn token(
    State(issuer): State<Issuer>,
    headers: HeaderMap,
    Form(form): Form<Fields>,
) -> Response {
    if !gateway_key_matches(&issuer, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let gate = issuer.transcript.lock().unwrap().exchange_gate.clone();
    if let Some((entered, resume)) = gate {
        entered.notify_one();
        resume.notified().await;
    }
    let mut transcript = issuer.transcript.lock().unwrap();
    transcript.grants.push(form.clone());
    if !is(&form, "client_id", issuer.client.id()) || !is(&form, "resource", &issuer.resource()) {
        return (StatusCode::BAD_REQUEST, "wrong client or resource").into_response();
    }
    let scope = match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {
            let Some(original) = form
                .get("code")
                .and_then(|code| transcript.pending_codes.remove(code))
            else {
                return (StatusCode::BAD_REQUEST, "unknown or reused code").into_response();
            };
            let challenge = form
                .get("code_verifier")
                .map(|verifier| URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())));
            if !is(&form, "redirect_uri", &original["redirect_uri"])
                || challenge.as_ref() != original.get("code_challenge")
            {
                return (StatusCode::BAD_REQUEST, "wrong redirect or PKCE verifier")
                    .into_response();
            }
            original["scope"].clone()
        }
        Some("refresh_token") if issuer.rotate => {
            let Some(scope) = form
                .get("refresh_token")
                .and_then(|token| transcript.refresh_tokens.remove(token))
            else {
                return (
                    StatusCode::BAD_REQUEST,
                    "unknown or already rotated refresh token",
                )
                    .into_response();
            };
            scope
        }
        _ => return (StatusCode::BAD_REQUEST, "unexpected grant").into_response(),
    };
    let generation = transcript.grants.len();
    let token = format!("fixture-user-token-{generation}");
    let expires_in = if issuer.rotate && generation <= 2 {
        4
    } else {
        3600
    };
    transcript.issued_tokens.insert(
        format!("Bearer {token}"),
        (
            scope.clone(),
            Instant::now() + Duration::from_secs(expires_in),
        ),
    );
    let mut result =
        json!({"access_token":token,"token_type":"Bearer","expires_in":expires_in,"scope":scope});
    if issuer.rotate {
        let refresh = format!("fixture-refresh-{generation}");
        transcript.refresh_tokens.insert(refresh.clone(), scope);
        result["refresh_token"] = json!(refresh);
    }
    Json(result).into_response()
}

fn authenticate(
    issuer: &Issuer,
    transcript: &mut Transcript,
    headers: &HeaderMap,
    method: &str,
) -> Result<(), Response> {
    if !gateway_key_matches(issuer, headers) {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let scope = auth
        .and_then(|auth| transcript.issued_tokens.get(auth))
        .filter(|(_, expiry)| Instant::now() < *expiry)
        .map(|(scope, _)| scope.as_str());
    let is_call = method == "tools/call";
    let (status, error, required_scope) = match scope {
        None => (StatusCode::UNAUTHORIZED, "invalid_token", READ),
        Some(scope) if is_call && transcript.requires_write && scope != WRITE => {
            (StatusCode::FORBIDDEN, "insufficient_scope", WRITE)
        }
        Some(_) => {
            if is_call {
                transcript.accepted_calls.push(auth.unwrap().to_owned());
            }
            if method == "sse/get" {
                transcript.accepted_sse_gets += 1;
            }
            return Ok(());
        }
    };
    if is_call {
        transcript.denied_calls += 1;
    }
    let challenge = format!(
        "Bearer error=\"{error}\", scope=\"{required_scope}\", resource_metadata=\"{}\"",
        issuer.metadata_url()
    );
    Err((status, [(header::WWW_AUTHENTICATE, challenge)]).into_response())
}

async fn mcp(
    State(issuer): State<Issuer>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let mut transcript = issuer.transcript.lock().unwrap();
    if let Err(response) = authenticate(&issuer, &mut transcript, &headers, method(&request)) {
        return response;
    }
    rpc_reply(&request).map_or_else(
        || StatusCode::ACCEPTED.into_response(),
        |value| Json(value).into_response(),
    )
}

async fn open_sse(State(issuer): State<Issuer>, headers: HeaderMap) -> Response {
    let mut transcript = issuer.transcript.lock().unwrap();
    if let Err(response) = authenticate(&issuer, &mut transcript, &headers, "sse/get") {
        return response;
    }
    transcript.streams.open()
}

async fn sse_message(
    State(issuer): State<Issuer>,
    Path(id): Path<usize>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let mut transcript = issuer.transcript.lock().unwrap();
    if let Err(response) = authenticate(&issuer, &mut transcript, &headers, method(&request)) {
        return response;
    }
    transcript.streams.reply(id, &request)
}

async fn browser_login(client: Client, consent: bool, transport: Transport) {
    let engine = Engine::start().await;
    let (_server, issuer) = Issuer::start(&engine, None, client, false, transport, false);
    let config = issuer.configure(&engine).await;
    issuer.login(&engine, &config, READ).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    assert_eq!(engine.detail(&config).await["auth_status"], "authenticated");
    engine.call_echo(&tool, "first-user-token").await;

    if consent {
        issuer.transcript.lock().unwrap().requires_write = true;
        let result = engine.execute_echo(&tool, "insufficient-scope").await;
        let messages = result["messages"].as_array().unwrap();
        assert!(
            messages
                .iter()
                .any(|message| message["tool_call_id"] == "call_echo"
                    && message["tool_failed"] == true),
            "403 must fail the tool call: {result}"
        );
        let deadline = Instant::now() + WAIT;
        loop {
            let detail = engine.detail(&config).await;
            if detail["auth_status"] == "needs_reauth" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "403 did not mark reauthentication required: {detail}"
            );
            sleep(Duration::from_millis(25)).await;
        }
        {
            let transcript = issuer.transcript.lock().unwrap();
            assert_eq!(
                transcript.denied_calls, 1,
                "no automatic replay of the denied tool call"
            );
            assert_eq!(transcript.accepted_calls, ["Bearer fixture-user-token-1"]);
            assert_eq!(
                transcript.grants.len(),
                1,
                "consent must be explicitly initiated"
            );
        }
        issuer.login(&engine, &config, WRITE).await;
        let tool = engine.echo_tool(&config, "auth-fixture").await;
        engine.call_echo(&tool, "expanded-consent-token").await;
    }

    let transcript = issuer.transcript.lock().unwrap();
    assert_eq!(
        transcript.registrations.len(),
        usize::from(client == Client::Dynamic)
    );
    assert_eq!(transcript.grants.len(), if consent { 2 } else { 1 });
    if transport == Transport::Sse {
        assert_eq!(transcript.accepted_sse_gets, 1);
    }
    if consent {
        assert_eq!(transcript.denied_calls, 1);
        assert_eq!(
            transcript.accepted_calls,
            ["Bearer fixture-user-token-1", "Bearer fixture-user-token-2"]
        );
    } else {
        assert_eq!(transcript.denied_calls, 0);
        assert_eq!(transcript.accepted_calls, ["Bearer fixture-user-token-1"]);
    }
}

#[tokio::test]
async fn browser_pkce_dynamic_client_registration() {
    browser_login(Client::Dynamic, false, Transport::Http).await;
}

#[tokio::test]
async fn browser_pkce_preregistered_client_and_consent_step_up() {
    browser_login(Client::Preregistered, true, Transport::Http).await;
}

#[tokio::test]
async fn invalid_access_token_prompts_reauth_without_replaying_the_tool() {
    let engine = Engine::start().await;
    let (_server, issuer) = Issuer::start(
        &engine,
        None,
        Client::Preregistered,
        false,
        Transport::Http,
        false,
    );
    let config = issuer.configure(&engine).await;
    issuer.login(&engine, &config, READ).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "before-token-revocation").await;
    assert!(issuer
        .transcript
        .lock()
        .unwrap()
        .issued_tokens
        .remove("Bearer fixture-user-token-1")
        .is_some());

    let denied = engine.execute_echo(&tool, "revoked-access-token").await;
    assert!(denied["messages"].as_array().unwrap().iter().any(|message| message["tool_call_id"] == "call_echo" && message["tool_failed"] == true), "revoked token did not fail: {denied}");
    assert_eq!(engine.detail(&config).await["auth_status"], "needs_reauth");
    {
        let transcript = issuer.transcript.lock().unwrap();
        assert_eq!(transcript.denied_calls, 1);
        assert_eq!(transcript.grants.len(), 1);
    }
    issuer.login(&engine, &config, READ).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "after-explicit-reauth").await;
    let transcript = issuer.transcript.lock().unwrap();
    assert_eq!(transcript.denied_calls, 1);
    assert_eq!(
        transcript.accepted_calls,
        ["Bearer fixture-user-token-1", "Bearer fixture-user-token-2"]
    );
}

#[tokio::test]
async fn browser_pkce_client_id_metadata_document() {
    browser_login(Client::MetadataDocument, false, Transport::Http).await;
}

#[tokio::test]
async fn browser_issuer_mismatch_stops_before_registration_or_token_exchange() {
    let engine = Engine::start().await;
    let (_server, issuer) =
        Issuer::start(&engine, None, Client::Dynamic, true, Transport::Http, false);
    let config = issuer.configure(&engine).await;
    let response = engine
        .post("/v1/mcp/oauth/start", json!({"config_path": config}))
        .await;
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(
        status,
        reqwest::StatusCode::BAD_GATEWAY,
        "issuer mismatch: {body}"
    );
    assert!(
        body.contains("issuer") && body.contains("match"),
        "must reject the discovered issuer mismatch: {body}"
    );
    let transcript = issuer.transcript.lock().unwrap();
    assert!(transcript.registrations.is_empty());
    assert!(transcript.authorizations.is_empty());
    assert!(transcript.grants.is_empty());
}

#[tokio::test]
async fn native_logout_invalidates_an_inflight_browser_callback() {
    let engine = Engine::start().await;
    let (_server, issuer) = Issuer::start(
        &engine,
        None,
        Client::Preregistered,
        false,
        Transport::Http,
        false,
    );
    let config = issuer.configure(&engine).await;
    let start = engine
        .post("/v1/mcp/oauth/start", json!({"config_path": config}))
        .await;
    assert_eq!(start.status(), reqwest::StatusCode::OK);
    let start: Value = start.json().await.unwrap();
    let authorization = engine
        .client
        .get(start["authorize_url"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(authorization.status(), reqwest::StatusCode::FOUND);
    let redirect = authorization.headers()[reqwest::header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    let entered = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    issuer.transcript.lock().unwrap().exchange_gate = Some((entered.clone(), resume.clone()));
    let client = engine.client.clone();
    let callback = tokio::spawn(async move { client.get(redirect).send().await.unwrap() });
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .expect("token exchange did not start");
    let logout = engine
        .post("/v1/mcp/oauth/logout", json!({"config_path": config}))
        .await;
    assert_eq!(logout.status(), reqwest::StatusCode::OK);
    resume.notify_one();
    let callback = callback.await.unwrap();
    assert!(callback
        .text()
        .await
        .unwrap()
        .contains("Authentication Failed"));
    assert_eq!(issuer.transcript.lock().unwrap().grants.len(), 1);
    assert_eq!(engine.detail(&config).await["auth_status"], "needs_login");
    assert_private_credentials(&config).await;
}

#[tokio::test]
async fn browser_pkce_hosted_https_callback_forwarded_to_worker() {
    const CALLBACK: &str = "https://refact-callback.invalid/v1/mcp/oauth/callback";
    let engine = Engine::start_with_callback(Some(CALLBACK)).await;
    let (_server, issuer) = Issuer::start(
        &engine,
        Some(CALLBACK),
        Client::Preregistered,
        false,
        Transport::Http,
        false,
    );
    let config = issuer.configure(&engine).await;
    issuer.login(&engine, &config, READ).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "hosted-callback").await;
    let transcript = issuer.transcript.lock().unwrap();
    assert_eq!(transcript.authorizations[0]["redirect_uri"], CALLBACK);
    assert_eq!(transcript.grants[0]["redirect_uri"], CALLBACK);
    assert_eq!(transcript.accepted_calls, ["Bearer fixture-user-token-1"]);
}

#[tokio::test]
async fn browser_pkce_legacy_sse() {
    browser_login(Client::Preregistered, false, Transport::Sse).await;
}

#[tokio::test]
async fn browser_pkce_rotates_token_on_use_and_after_engine_restart() {
    let engine = Engine::start().await;
    let (_server, issuer) = Issuer::start(
        &engine,
        None,
        Client::Preregistered,
        false,
        Transport::Http,
        true,
    );
    let config = issuer.configure(&engine).await;
    issuer.login(&engine, &config, READ).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "before-rotation").await;
    let first_expiry =
        issuer.transcript.lock().unwrap().issued_tokens["Bearer fixture-user-token-1"].1;
    tokio::time::sleep_until(first_expiry + Duration::from_millis(50)).await;
    engine.call_echo(&tool, "after-first-rotation").await;
    assert_private_credentials(&config).await;
    let second_expiry = {
        let transcript = issuer.transcript.lock().unwrap();
        assert_eq!(transcript.grants.len(), 2);
        assert_eq!(transcript.grants[1]["grant_type"], "refresh_token");
        assert_eq!(transcript.grants[1]["refresh_token"], "fixture-refresh-1");
        assert_eq!(transcript.grants[1]["resource"], issuer.resource());
        assert_eq!(
            transcript.accepted_calls,
            ["Bearer fixture-user-token-1", "Bearer fixture-user-token-2"]
        );
        transcript.issued_tokens["Bearer fixture-user-token-2"].1
    };
    tokio::time::sleep_until(second_expiry + Duration::from_millis(50)).await;
    let engine = engine.restart().await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine
        .call_echo(&tool, "restart-uses-persisted-rotation")
        .await;
    assert_private_credentials(&config).await;
    let transcript = issuer.transcript.lock().unwrap();
    assert_eq!(
        transcript.authorizations.len(),
        1,
        "restart must not restart browser sign-in"
    );
    assert_eq!(transcript.grants.len(), 3);
    assert_eq!(transcript.grants[2]["grant_type"], "refresh_token");
    assert_eq!(transcript.grants[2]["refresh_token"], "fixture-refresh-2");
    assert_eq!(transcript.grants[2]["resource"], issuer.resource());
    assert_eq!(
        transcript.denied_calls, 0,
        "never send the expired token or replay a call"
    );
    assert_eq!(
        transcript.accepted_calls,
        [
            "Bearer fixture-user-token-1",
            "Bearer fixture-user-token-2",
            "Bearer fixture-user-token-3"
        ]
    );
}

fn gateway_key_matches(issuer: &Issuer, headers: &HeaderMap) -> bool {
    let key = headers
        .get("x-litellm-api-key")
        .and_then(|value| value.to_str().ok());
    if issuer.client == Client::Managed {
        key == Some(concat!("Bearer ", "fixture-litellm-api-key"))
    } else {
        key.is_none()
    }
}

fn gateway_account(headers: &HeaderMap, body: Value) -> Response {
    let key = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if key != Some(concat!("Bearer ", "fixture-litellm-api-key")) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(body).into_response()
}

async fn gateway_inventory(headers: HeaderMap) -> Response {
    gateway_account(
        &headers,
        json!([{"server_id":"fixture", "server_name":"Fixture", "auth_type":"oauth2", "transport":"http"}]),
    )
}

async fn gateway_empty(headers: HeaderMap) -> Response {
    gateway_account(&headers, json!({}))
}

async fn gateway_models(headers: HeaderMap) -> Response {
    gateway_account(
        &headers,
        json!({"data":[{"id":"mcp-auth-fixture-no-model"}]}),
    )
}

#[tokio::test]
async fn managed_litellm_gateway_requires_api_key_and_user_oauth_on_tool_calls() {
    let engine = Engine::start().await;
    let (_server, issuer) = Issuer::start(
        &engine,
        None,
        Client::Managed,
        false,
        Transport::Http,
        false,
    );
    let response = engine
        .post(
            "/v1/providers/auth-fixture",
            json!({
                "base_provider":"litellm", "display_name":"MCP Auth Fixture", "enabled":true,
                "endpoint":issuer.base, "api_key":GATEWAY_KEY,
            }),
        )
        .await;
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "save LiteLLM provider: {}",
        response.text().await.unwrap()
    );
    let response = engine
        .post(
            "/v1/providers/auth-fixture/litellm/mcp/fixture/enable",
            json!({}),
        )
        .await;
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "enable managed MCP: {body}"
    );
    let inventory: Value = serde_json::from_str(&body).unwrap();
    let server = &inventory["servers"][0];
    assert_eq!(server["server_id"], "fixture");
    assert_eq!(server["enabled"], true);
    let config = server["integration_path"].as_str().unwrap();
    engine.wait_for_admitted(config).await;
    issuer.login(&engine, config, READ).await;
    let tool = engine.echo_tool(config, "auth-fixture").await;
    engine.call_echo(&tool, "managed-gateway-oauth").await;
    let transcript = issuer.transcript.lock().unwrap();
    assert_eq!(transcript.registrations.len(), 1);
    assert_eq!(transcript.grants.len(), 1);
    assert_eq!(transcript.accepted_calls, ["Bearer fixture-user-token-1"]);
}
