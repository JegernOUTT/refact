use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{OriginalUri, Path, Query, State};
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
use super::tls::{fixture_client, HttpsServer};
use super::{loopback_listener, sleep, Duration, Engine, HttpServer, Instant, WAIT};

const CIMD_PATH: &str = "/refact-client.json";
const CALLBACK_PATH: &str = "/v1/mcp/oauth/callback";
const PREREG_ID: &str = "fixture-preregistered-client";
const DCR_ID: &str = "fixture-dynamic-client";
const READ: &str = "mcp.read";
const WRITE: &str = "mcp.read mcp.write";
const GATEWAY_KEY: &str = "fixture-litellm-api-key";
const MANAGED_PATH: &str = "/Fixture/mcp";
type Fields = BTreeMap<String, String>;

#[derive(Clone, Debug, Eq, PartialEq)]
enum Client {
    Dynamic,
    Managed,
    Preregistered,
    MetadataDocument(String),
}

impl Client {
    fn id(&self) -> &str {
        match self {
            Self::Dynamic | Self::Managed => DCR_ID,
            Self::Preregistered => PREREG_ID,
            Self::MetadataDocument(url) => url,
        }
    }

    fn advertises_dynamic_registration(&self) -> bool {
        matches!(self, Self::Dynamic | Self::Managed)
    }

    fn settings(&self) -> Value {
        match self {
            Self::Dynamic | Self::Managed => json!({}),
            Self::Preregistered => json!({"oauth2_client_id": PREREG_ID}),
            Self::MetadataDocument(url) => json!({"oauth2_client_metadata_url": url}),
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
    authorization_headers: Vec<String>,
    exchange_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[derive(Clone)]
struct Issuer {
    base: String,
    callback: String,
    client: Client,
    metadata_fetcher: Option<reqwest::Client>,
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
                .unwrap_or_else(|| format!("{}{CALLBACK_PATH}", engine.server.base)),
            metadata_fetcher: matches!(&client, Client::MetadataDocument(_)).then(fixture_client),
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
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route("/v1/mcp/server", get(gateway_inventory))
        .route("/v1/mcp/server/health", get(gateway_empty))
        .route(
            "/v1/mcp/server/:id/oauth-user-credential/status",
            get(gateway_empty),
        )
        .route("/v1/mcp/server/:id/user-env-vars", get(gateway_empty))
        .route("/v1/models", get(gateway_models));
        let router = if issuer.client.advertises_dynamic_registration() {
            router.route("/register", post(register))
        } else {
            router
        };
        (
            HttpServer::start(router.with_state(issuer.clone()), listener),
            issuer,
        )
    }

    async fn assert_no_registration_endpoint(&self, engine: &Engine) {
        let metadata: Value = engine
            .client
            .get(format!(
                "{}/.well-known/oauth-authorization-server",
                self.base
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(metadata.get("registration_endpoint").is_none());
        let response = engine
            .client
            .post(format!("{}/register", self.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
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

    async fn validate_client_metadata(
        &self,
        url: &str,
        redirect_uri: &str,
    ) -> Result<(), &'static str> {
        let fetcher = self.metadata_fetcher.as_ref().expect("CIMD client");
        let response = fetcher
            .get(url)
            .send()
            .await
            .map_err(|_| "client metadata fetch failed")?;
        if !response.status().is_success() {
            return Err("client metadata fetch failed");
        }
        let document: Value = response
            .json()
            .await
            .map_err(|_| "malformed client metadata document")?;
        if document["client_id"] != url
            || document["token_endpoint_auth_method"] != "none"
            || !document["redirect_uris"]
                .as_array()
                .is_some_and(|uris| uris.iter().any(|uri| uri == redirect_uri))
        {
            return Err("client metadata document does not authorize this request");
        }
        Ok(())
    }

    async fn login(&self, engine: &Engine, config: &str, expected_scope: &str) {
        self.login_with_browser(engine, config, expected_scope, &engine.client)
            .await;
    }

    async fn login_with_browser(
        &self,
        engine: &Engine,
        config: &str,
        expected_scope: &str,
        browser: &reqwest::Client,
    ) {
        let response = self
            .start_browser_authorization(engine, config, expected_scope, browser)
            .await;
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
        let response = browser.get(redirect).send().await.unwrap();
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

    async fn start_browser_authorization(
        &self,
        engine: &Engine,
        config: &str,
        expected_scope: &str,
        browser: &reqwest::Client,
    ) -> reqwest::Response {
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

        browser.get(url).send().await.unwrap()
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
    let mut metadata = json!({
        "issuer": if issuer.mismatch { format!("{}/wrong-issuer", issuer.base) } else { issuer.base.clone() },
        "authorization_endpoint": format!("{}/authorize", issuer.base),
        "token_endpoint": format!("{}/token", issuer.base),
        "response_types_supported": ["code"], "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"], "code_challenge_methods_supported": ["S256"],
        "scopes_supported": [READ, "mcp.write"], "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": issuer.client == Client::Managed,
    });
    if issuer.client.advertises_dynamic_registration() {
        metadata["registration_endpoint"] = json!(format!("{}/register", issuer.base));
    }
    Json(metadata).into_response()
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
    if !is(&query, "response_type", "code")
        || !is(&query, "client_id", issuer.client.id())
        || !is(&query, "resource", &issuer.resource())
        || !is(&query, "redirect_uri", &issuer.callback)
        || !is(&query, "code_challenge_method", "S256")
        || !query
            .get("code_challenge")
            .is_some_and(|value| value.len() == 43)
        || !query.get("state").is_some_and(|value| !value.is_empty())
    {
        return (StatusCode::BAD_REQUEST, "unexpected authorize parameters").into_response();
    }
    if matches!(&issuer.client, Client::MetadataDocument(_)) {
        if let Err(error) = issuer
            .validate_client_metadata(&query["client_id"], &query["redirect_uri"])
            .await
        {
            return (StatusCode::BAD_REQUEST, error).into_response();
        }
    }
    let mut transcript = issuer.transcript.lock().unwrap();
    let scope = if transcript.requires_write {
        WRITE
    } else {
        READ
    };
    if !is(&query, "scope", scope)
        || (matches!(issuer.client, Client::Dynamic | Client::Managed)
            && transcript.registrations.is_empty())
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
    if issuer.client == Client::Managed {
        redirect.query_pairs_mut().append_pair("iss", &issuer.base);
    }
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
    transcript
        .authorization_headers
        .extend(auth.map(str::to_owned));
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
    if issuer.client == Client::Preregistered {
        issuer.assert_no_registration_endpoint(&engine).await;
    }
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
        usize::from(issuer.client == Client::Dynamic)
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
    let engine = Engine::start().await;
    let listener = loopback_listener();
    let client_id = format!("{}{CIMD_PATH}", HttpsServer::base(&listener));
    let document = json!({
        "client_id": client_id,
        "client_name": "Refact CIMD Fixture",
        "redirect_uris": [format!("{}{CALLBACK_PATH}", engine.server.base)],
        "token_endpoint_auth_method": "none",
    });
    let (_document_server, fetches) =
        serve_client_metadata(listener, StatusCode::OK, document.to_string());
    let (_server, issuer) = Issuer::start(
        &engine,
        None,
        Client::MetadataDocument(client_id.clone()),
        false,
        Transport::Http,
        false,
    );
    issuer.assert_no_registration_endpoint(&engine).await;
    let config = issuer.configure(&engine).await;
    issuer.login(&engine, &config, READ).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    assert_eq!(engine.detail(&config).await["auth_status"], "authenticated");
    engine.call_echo(&tool, "cimd-user-token").await;
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    let transcript = issuer.transcript.lock().unwrap();
    assert!(transcript.registrations.is_empty(), "CIMD must not use DCR");
    assert_eq!(transcript.authorizations.len(), 1);
    assert_eq!(transcript.authorizations[0]["client_id"], client_id);
    assert_eq!(transcript.grants.len(), 1);
    assert_eq!(transcript.grants[0]["client_id"], client_id);
    assert_eq!(transcript.denied_calls, 0);
    assert_eq!(transcript.accepted_calls, ["Bearer fixture-user-token-1"]);
}

fn serve_client_metadata(
    listener: std::net::TcpListener,
    status: StatusCode,
    body: String,
) -> (HttpsServer, Arc<AtomicUsize>) {
    let fetches = Arc::new(AtomicUsize::new(0));
    let observe = fetches.clone();
    let router = Router::new().route(
        CIMD_PATH,
        get(move || async move {
            observe.fetch_add(1, Ordering::Relaxed);
            (status, [(header::CONTENT_TYPE, "application/json")], body)
        }),
    );
    (HttpsServer::start(router, listener), fetches)
}

async fn assert_client_metadata_rejected(status: StatusCode, body: &str, expected_error: &str) {
    let engine = Engine::start().await;
    let listener = loopback_listener();
    let client_id = format!("{}{CIMD_PATH}", HttpsServer::base(&listener));
    let (_document_server, fetches) = serve_client_metadata(listener, status, body.to_owned());
    let (_server, issuer) = Issuer::start(
        &engine,
        None,
        Client::MetadataDocument(client_id),
        false,
        Transport::Http,
        false,
    );
    let config = issuer.configure(&engine).await;
    let response = issuer
        .start_browser_authorization(&engine, &config, READ, &engine.client)
        .await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(reqwest::header::LOCATION));
    assert_eq!(response.text().await.unwrap(), expected_error);
    assert_eq!(fetches.load(Ordering::Relaxed), 1);
    let transcript = issuer.transcript.lock().unwrap();
    assert!(transcript.registrations.is_empty());
    assert!(transcript.authorizations.is_empty());
    assert!(transcript.pending_codes.is_empty());
    assert!(transcript.grants.is_empty());
}

#[tokio::test]
async fn browser_pkce_rejects_malformed_client_id_metadata_document() {
    assert_client_metadata_rejected(
        StatusCode::OK,
        "{invalid json",
        "malformed client metadata document",
    )
    .await;
}

#[tokio::test]
async fn browser_pkce_rejects_unavailable_client_id_metadata_document() {
    assert_client_metadata_rejected(
        StatusCode::SERVICE_UNAVAILABLE,
        "",
        "client metadata fetch failed",
    )
    .await;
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
    // The logout reloaded the server; read the state its new session settles on.
    let detail = engine.settled_detail(&config).await;
    assert_eq!(detail["auth_status"], "needs_login", "{detail}");
    assert_private_credentials(&config).await;
}

#[tokio::test]
async fn browser_pkce_hosted_https_callback_forwarded_to_worker() {
    let listener = loopback_listener();
    let callback = format!("{}{CALLBACK_PATH}", HttpsServer::base(&listener));
    let engine = Engine::start_with_callback(Some(&callback)).await;
    let worker = engine.server.base.clone();
    let ingress_client = engine.client.clone();
    let received = Arc::new(Mutex::new(Vec::new()));
    let observe = received.clone();
    let ingress = Router::new().route(
        CALLBACK_PATH,
        get(
            move |OriginalUri(uri): OriginalUri, Query(query): Query<Fields>| async move {
                observe.lock().unwrap().push(query);
                let response = ingress_client
                    .get(format!("{worker}{uri}"))
                    .send()
                    .await
                    .unwrap();
                let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
                (status, axum::response::Html(response.text().await.unwrap()))
            },
        ),
    );
    let _ingress = HttpsServer::start(ingress, listener);
    assert!(engine
        .client
        .get(&callback)
        .send()
        .await
        .unwrap_err()
        .is_connect());
    assert!(received.lock().unwrap().is_empty());
    let (_server, issuer) = Issuer::start(
        &engine,
        Some(&callback),
        Client::Preregistered,
        false,
        Transport::Http,
        false,
    );
    let config = issuer.configure(&engine).await;
    issuer
        .login_with_browser(&engine, &config, READ, &fixture_client())
        .await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "hosted-callback").await;
    let transcript = issuer.transcript.lock().unwrap();
    let received = received.lock().unwrap();
    assert_eq!(
        received.len(),
        1,
        "browser must reach the HTTPS ingress exactly once"
    );
    assert_eq!(transcript.authorizations.len(), 1);
    assert_eq!(transcript.grants.len(), 1);
    assert_eq!(transcript.authorizations[0]["redirect_uri"], callback);
    assert_eq!(transcript.grants[0]["redirect_uri"], callback);
    assert_eq!(received[0]["state"], transcript.authorizations[0]["state"]);
    assert_eq!(received[0]["code"], transcript.grants[0]["code"]);
    assert_eq!(transcript.accepted_calls, ["Bearer fixture-user-token-1"]);
}

#[tokio::test]
async fn legacy_yaml_oauth_is_deleted_on_restart_and_requires_fresh_sign_in() {
    let engine = Engine::start().await;
    let listener = loopback_listener();
    let callback = format!("http://{}{CALLBACK_PATH}", listener.local_addr().unwrap());
    let (_server, issuer) = Issuer::start(
        &engine,
        Some(&callback),
        Client::Preregistered,
        false,
        Transport::Http,
        false,
    );
    let config = issuer.configure(&engine).await;
    let original = tokio::fs::read_to_string(&config).await.unwrap();
    let mut legacy: serde_yaml::Value = serde_yaml::from_str(&original).unwrap();
    legacy["oauth_tokens"] = serde_yaml::to_value(json!({
        "access_token": "discarded-access", "refresh_token": "discarded-refresh",
        "client_secret": "discarded-secret", "bound_url": issuer.resource(),
        "bound_issuer": issuer.base, "expires_at": 0, "scopes": ["legacy.scope"]
    }))
    .unwrap();
    tokio::fs::write(&config, serde_yaml::to_string(&legacy).unwrap())
        .await
        .unwrap();
    let Engine {
        server,
        dirs,
        ..
    } = engine;
    drop(server);
    let engine = Engine::start_with_dirs_and_listener(dirs, true, None, listener).await;
    assert_private_credentials(&config).await;
    engine.wait_for_admitted(&config).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let detail = engine.detail(&config).await;
        if detail["auth_status"] == "needs_login" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected fresh sign-in: {detail}"
        );
        sleep(Duration::from_millis(25)).await;
    }
    assert!(issuer.transcript.lock().unwrap().grants.is_empty());
    assert!(issuer.transcript.lock().unwrap().accepted_calls.is_empty());
    let store = engine.dirs.path().join(".config/refact/mcp_oauth_tokens");
    assert!(!store.exists(), "inline credentials must not be migrated");

    issuer.login(&engine, &config, READ).await;
    let tool = engine.echo_tool(&config, "auth-fixture").await;
    engine.call_echo(&tool, "fresh-sign-in").await;
    let transcript = issuer.transcript.lock().unwrap();
    assert_eq!(transcript.grants.len(), 1);
    assert!(!transcript
        .authorization_headers
        .iter()
        .any(|header| header.contains("discarded")));
    assert!(
        store.is_dir(),
        "fresh credentials must use the private store"
    );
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
    let wrong_issuer = issuer
        .start_browser_authorization(&engine, config, READ, &engine.client)
        .await;
    assert_eq!(wrong_issuer.status(), reqwest::StatusCode::FOUND);
    let location = wrong_issuer.headers()[reqwest::header::LOCATION]
        .to_str()
        .unwrap();
    let mut wrong_callback = Url::parse(location).unwrap();
    let fields: Fields = wrong_callback.query_pairs().into_owned().collect();
    wrong_callback.set_query(None);
    wrong_callback
        .query_pairs_mut()
        .append_pair("state", &fields["state"])
        .append_pair("code", &fields["code"])
        .append_pair("iss", &format!("{}/other", issuer.base));
    let rejected = engine
        .client
        .get(wrong_callback)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        rejected.contains("Authentication Failed") && rejected.contains("issuer does not match"),
        "{rejected}"
    );

    let start: Value = engine
        .post(
            "/v1/mcp/oauth/start",
            json!({"config_path": config, "scopes": [READ]}),
        )
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let response = engine
        .post(
            "/v1/mcp/oauth/exchange",
            json!({"session_id": start["session_id"], "code": "unused"}),
        )
        .await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("missing its issuer"));
    assert!(issuer.transcript.lock().unwrap().grants.is_empty());

    issuer.login(&engine, config, READ).await;
    let tool = engine.echo_tool(config, "auth-fixture").await;
    engine.call_echo(&tool, "managed-gateway-oauth").await;
    let transcript = issuer.transcript.lock().unwrap();
    assert_eq!(transcript.registrations.len(), 3);
    assert_eq!(transcript.grants.len(), 1);
    assert_eq!(transcript.accepted_calls, ["Bearer fixture-user-token-1"]);
}
