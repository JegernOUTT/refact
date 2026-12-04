use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use hyper::StatusCode;
use refact_privacy::{Destination, DestinationId, DestinationKind, PrivacyPolicy};
use serde::Serialize;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::files_correction::registered_worktree_path_mappings;
use crate::files_in_workspace::strictest_zone_for_path;

#[derive(Debug, Serialize)]
pub struct PrivacyPolicyResponse {
    pub policy: PrivacyPolicy,
    pub filename_filter_enabled: bool,
    pub effective_filename_filter_enabled: bool,
    pub destinations: Vec<Destination>,
    pub match_counts: BTreeMap<String, usize>,
    pub discovery_deferred: bool,
    pub error: Option<String>,
    pub source_paths: Vec<String>,
    pub has_project_overrides: bool,
}

#[derive(Debug, Serialize)]
pub struct PrivacyStatusResponse {
    pub platform: String,
    pub config_error: Option<String>,
}

#[cfg(test)]
pub async fn handle_v1_privacy_policy_get(
    State(app): State<AppState>,
) -> Result<Json<PrivacyPolicyResponse>, ScratchError> {
    crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
    Ok(Json(build_policy_response(&app).await?))
}

pub async fn handle_v1_privacy_policy_post(
    State(app): State<AppState>,
    Json(policy): Json<PrivacyPolicy>,
) -> Result<Json<PrivacyPolicyResponse>, ScratchError> {
    if policy
        .blocked
        .iter()
        .chain(policy.zones.iter().flat_map(|zone| zone.patterns.iter()))
        .any(|pattern| {
            let normalized = pattern.replace('\\', "/");
            let literal = normalized.trim_matches(|c: char| c == '/' || c.is_whitespace());
            literal.is_empty()
                || literal == "."
                || (literal.len() == 2
                    && literal.as_bytes()[0].is_ascii_alphabetic()
                    && literal.ends_with(':'))
        })
    {
        return Err(ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Privacy patterns must not be empty, dot, or drive-root literals; use ** to mean everything".to_string(),
        ));
    }
    policy.compile().map_err(|error| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid privacy policy: {error}"),
        )
    })?;
    crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
        .await
        .map_err(|error| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    Ok(Json(build_saved_policy_response(&app).await))
}

pub(crate) fn privacy_status_projection(app: &AppState) -> PrivacyStatusResponse {
    let config_error = {
        let load = app.gcx.privacy_policy_load.read().unwrap();
        match &load.error {
            Some(_) => Some("Privacy policy is invalid or unreadable".to_owned()),
            None => crate::privacy::project_error_summary(&load),
        }
    };
    PrivacyStatusResponse {
        platform: std::env::consts::OS.to_string(),
        config_error,
    }
}

pub(crate) async fn privacy_policy_projection(app: &AppState, reload: bool) -> Option<PrivacyPolicyResponse> {
    if reload {
        if let Err(error) = crate::privacy::reload_privacy(app.gcx.clone()).await {
            tracing::warn!(%error, "Could not reload privacy settings");
            return None;
        }
    }
    let load = app.gcx.privacy_policy_load.read().unwrap().clone();
    let effective = load.policy.as_ref().clone();
    let policy = crate::privacy::global_only_policy(app.gcx.clone())
        .await
        .unwrap_or_else(|| effective.clone());
    let gcx = app.gcx.clone();
    let count_policy = effective.clone();
    let counts = tokio::task::spawn_blocking(move || compute_match_counts(&gcx, &count_policy));
    let caps = app.gcx.caps_state.read().await.caps.clone();
    let destinations = collect_destinations_from_caps(app, &effective, caps.as_deref()).await;
    let mut projection = policy_response(policy, effective, load, destinations, counts.await.ok()??, false);
    projection.error = projection.error.map(|_| "Privacy policy is invalid or unreadable".to_owned());
    Some(projection)
}

#[cfg(test)]
async fn build_policy_response(app: &AppState) -> Result<PrivacyPolicyResponse, ScratchError> {
    let load = app.gcx.privacy_policy_load.read().unwrap().clone();
    let effective = load.policy.as_ref().clone();
    let policy = crate::privacy::global_only_policy(app.gcx.clone())
        .await
        .unwrap_or_else(|| effective.clone());
    let destinations = collect_destinations(app, &effective).await;
    let match_counts = live_match_counts(app, &effective)?;
    Ok(policy_response(
        policy,
        effective,
        load,
        destinations,
        match_counts,
        false,
    ))
}

async fn build_saved_policy_response(app: &AppState) -> PrivacyPolicyResponse {
    let load = app.gcx.privacy_policy_load.read().unwrap().clone();
    let effective = load.policy.as_ref().clone();
    let policy = crate::privacy::global_only_policy(app.gcx.clone())
        .await
        .unwrap_or_else(|| effective.clone());
    policy_response(policy, effective, load, Vec::new(), BTreeMap::new(), true)
}

fn policy_response(
    policy: PrivacyPolicy,
    effective: PrivacyPolicy,
    load: refact_privacy::PolicyLoad,
    destinations: Vec<Destination>,
    match_counts: BTreeMap<String, usize>,
    discovery_deferred: bool,
) -> PrivacyPolicyResponse {
    let has_project_overrides = policy != effective;
    PrivacyPolicyResponse {
        filename_filter_enabled: policy.filename_filter_enabled(),
        effective_filename_filter_enabled: effective.filename_filter_enabled(),
        policy,
        destinations,
        match_counts,
        discovery_deferred,
        error: load.error.clone().or_else(|| crate::privacy::project_error_summary(&load)),
        source_paths: load
            .source_paths
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        has_project_overrides,
    }
}

pub(crate) async fn collect_destinations(
    app: &AppState,
    policy: &PrivacyPolicy,
) -> Vec<Destination> {
    let caps = crate::global_context::try_load_caps_quickly_if_not_present(app.gcx.clone(), 0)
        .await
        .ok();
    collect_destinations_from_caps(app, policy, caps.as_deref()).await
}

async fn collect_destinations_from_caps(
    app: &AppState,
    policy: &PrivacyPolicy,
    caps: Option<&crate::caps::CodeAssistantCaps>,
) -> Vec<Destination> {
    let mut destinations = Vec::new();
    if let Some(caps) = caps {
        for model in caps.chat_models.values() {
            let id = provider_id(&model.base.id);
            destinations.push(Destination {
                id: DestinationId(id.clone()),
                kind: DestinationKind::Provider,
                display_name: id,
            });
        }
    }
    let mut mcp_paths =
        crate::integrations::setting_up_integrations::integrations_all(app.gcx.clone(), false)
            .await
            .integrations
            .into_iter()
            .filter(|record| record.integr_name.starts_with("mcp_") && record.integr_config_exists)
            .map(|record| record.integr_config_path)
            .collect::<Vec<_>>();
    {
        let sessions = app.gcx.integration_sessions.lock().await;
        mcp_paths.extend(sessions.keys().cloned());
    }
    for path in mcp_paths {
        let id = crate::integrations::mcp::mcp_interactions::server_name_from_config_path(&path);
        destinations.push(Destination {
            id: DestinationId(id.clone()),
            kind: DestinationKind::Mcp,
            display_name: id,
        });
    }
    let known_ids = destinations
        .iter()
        .map(|destination| destination.id.0.clone())
        .collect::<HashSet<_>>();
    for id in policy
        .zones
        .iter()
        .flat_map(|zone| zone.send_to.iter())
        .filter(|id| id.as_str() != "*" && !known_ids.contains(id.as_str()))
    {
        destinations.push(Destination {
            id: DestinationId(id.clone()),
            kind: DestinationKind::Provider,
            display_name: id.clone(),
        });
    }
    destinations.sort_by(|left, right| destination_key(left).cmp(&destination_key(right)));
    destinations.dedup_by(|left, right| left.id == right.id && left.kind == right.kind);
    destinations
}

const MATCH_COUNTS_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60);

fn policy_fingerprint(policy: &PrivacyPolicy) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(policy)
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish()
}

pub(crate) fn live_match_counts(
    app: &AppState,
    policy: &PrivacyPolicy,
) -> Result<BTreeMap<String, usize>, ScratchError> {
    let fingerprint = policy_fingerprint(policy);
    let (cached, cold, needs_refresh) = {
        let cache = app
            .gcx
            .privacy_match_counts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fresh = cache.fingerprint == fingerprint
            && cache
                .computed_at
                .is_some_and(|at| at.elapsed() < MATCH_COUNTS_MAX_AGE);
        (
            cache.counts.clone(),
            cache.computed_at.is_none(),
            !fresh && !cache.computing,
        )
    };
    if cold {
        let counts = compute_match_counts(&app.gcx, policy).unwrap_or_default();
        let mut cache = app
            .gcx
            .privacy_match_counts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.counts = counts.clone();
        cache.fingerprint = fingerprint;
        cache.computed_at = Some(std::time::Instant::now());
        return Ok(counts);
    }
    if needs_refresh {
        spawn_match_counts_refresh(app.gcx.clone(), policy.clone(), fingerprint);
    }
    Ok(cached)
}

fn spawn_match_counts_refresh(
    gcx: Arc<crate::global_context::GlobalContext>,
    policy: PrivacyPolicy,
    fingerprint: u64,
) {
    {
        let mut cache = gcx
            .privacy_match_counts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.computing {
            return;
        }
        cache.computing = true;
    }
    tokio::task::spawn_blocking(move || {
        let computed = compute_match_counts(&gcx, &policy);
        let mut cache = gcx
            .privacy_match_counts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.computing = false;
        if let Some(counts) = computed {
            cache.counts = counts;
            cache.fingerprint = fingerprint;
            cache.computed_at = Some(std::time::Instant::now());
        }
    });
}

fn compute_match_counts(
    gcx: &Arc<crate::global_context::GlobalContext>,
    policy: &PrivacyPolicy,
) -> Option<BTreeMap<String, usize>> {
    let compiled = policy.compile().ok()?;
    let mappings = registered_worktree_path_mappings(gcx.cache_dir.as_path());
    let workspace_roots = gcx
        .documents_state
        .workspace_folders
        .lock()
        .unwrap()
        .clone();
    let files = gcx.documents_state.workspace_files.lock().unwrap().clone();
    let mut counts = policy
        .zones
        .iter()
        .map(|zone| (zone.name.clone(), 0))
        .collect::<BTreeMap<_, _>>();
    counts.entry("blocked".to_string()).or_default();
    for path in files {
        let zone = strictest_zone_for_path(&compiled, &path, &workspace_roots, &mappings);
        *counts.entry(zone.name.clone()).or_default() += 1;
    }
    Some(counts)
}

fn provider_id(model_id: &str) -> String {
    model_id
        .split_once('/')
        .map_or(model_id, |(provider, _)| provider)
        .to_string()
}

fn destination_key(destination: &Destination) -> (u8, &str) {
    let kind = match destination.kind {
        DestinationKind::Provider => 0,
        DestinationKind::Mcp => 1,
        DestinationKind::SubagentModel => 2,
    };
    (kind, destination.id.0.as_str())
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use hyper::body::to_bytes;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::privacy::{FilePrivacySettings, PrivacySettings};

    async fn test_app() -> (tempfile::TempDir, tempfile::TempDir, AppState) {
        let cache = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            cache.path().to_path_buf(),
            config.path().to_path_buf(),
        )
        .await;
        *gcx.privacy_settings.write().unwrap() = Arc::new(PrivacySettings {
            privacy_rules: FilePrivacySettings {
                blocked: Vec::new(),
                only_send_to_servers_I_control: Vec::new(),
            },
            loaded_ts: 0,
        });
        (cache, config, AppState::from_gcx(gcx).await)
    }

    async fn json_request(router: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body()).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn post_json(uri: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn policy(secret_path: &str) -> Value {
        json!({
            "blocked": [],
            "zones": [
                {
                    "name": "secrets",
                    "patterns": [secret_path],
                    "send_to": ["trusted"]
                },
                {
                    "name": "normal",
                    "patterns": ["**"],
                    "send_to": ["*"]
                }
            ]
        })
    }

    #[tokio::test]
    async fn privacy_policy_post_rejects_empty_patterns() {
        let (_cache, _config, app) = test_app().await;
        let router = crate::http::routers::make_refact_http_server(app);
        for pattern in ["", " ", "\t\n", "/", " / ", ".", "./", "C:\\", "c:"] {
            for blocked in [false, true] {
                let mut body = policy(".env");
                if blocked {
                    body["blocked"] = json!([pattern]);
                } else {
                    body["zones"][0]["patterns"] = json!([pattern]);
                }
                let response = router
                    .clone()
                    .oneshot(post_json("/v1/privacy/policy", body))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
                let body = to_bytes(response.into_body()).await.unwrap();
                assert!(String::from_utf8_lossy(&body).contains("use ** to mean everything"));
            }
        }
    }

    #[tokio::test]
    async fn privacy_policy_post_defers_discovery_and_projection_returns_complete_response() {
        let (_cache, config, app) = test_app().await;
        let secret = config.path().join("secret.env");
        let normal = config.path().join("normal.rs");
        tokio::fs::write(&secret, "secret").await.unwrap();
        tokio::fs::write(&normal, "normal").await.unwrap();
        *app.gcx.documents_state.workspace_files.lock().unwrap() =
            vec![secret.clone(), normal.clone()];
        tokio::fs::write(
            config.path().join("privacy.yaml"),
            "hooks:\n  trusted_projects:\n    - /kept\n",
        )
        .await
        .unwrap();
        let router = crate::http::routers::make_refact_http_server(app.clone());

        let (status, posted) = json_request(
            router.clone(),
            post_json("/v1/privacy/policy", policy(&secret.to_string_lossy())),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(posted["policy"]["zones"][0]["name"], "secrets");
        assert_eq!(posted["filename_filter_enabled"], true);
        assert_eq!(posted["effective_filename_filter_enabled"], true);
        assert_eq!(posted["match_counts"], json!({}));
        assert_eq!(posted["destinations"], json!([]));
        assert_eq!(posted["discovery_deferred"], true);
        assert!(posted["error"].is_null());
        assert_eq!(
            posted["source_paths"],
            json!([config
                .path()
                .join("privacy.yaml")
                .to_string_lossy()
                .into_owned()])
        );
        assert_eq!(posted["has_project_overrides"], false);

        let loaded =
            serde_json::to_value(privacy_policy_projection(&app, true).await.unwrap()).unwrap();
        assert_eq!(loaded["policy"], posted["policy"]);
        assert_eq!(loaded["discovery_deferred"], false);
        assert_eq!(loaded["match_counts"]["secrets"], 1);
        assert_eq!(loaded["match_counts"]["normal"], 1);
        assert!(loaded["destinations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|destination| destination["id"] == "trusted"));

        let mut switched_off = loaded["policy"].clone();
        switched_off["enabled"] = json!(false);
        let (status, saved_policy) = json_request(
            router,
            post_json("/v1/privacy/policy", switched_off.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved_policy["policy"], switched_off);
        assert_eq!(saved_policy["filename_filter_enabled"], false);
        assert_eq!(saved_policy["effective_filename_filter_enabled"], false);

        let saved = tokio::fs::read_to_string(config.path().join("privacy.yaml"))
            .await
            .unwrap();
        let saved: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert_eq!(saved["hooks"]["trusted_projects"][0], "/kept");
    }

    #[tokio::test]
    async fn privacy_policy_save_replaces_and_backs_up_malformed_config() {
        let (_cache, config, app) = test_app().await;
        let path = config.path().join("privacy.yaml");
        let malformed = "privacy_rules: [";
        tokio::fs::write(&path, malformed).await.unwrap();
        let router = crate::http::routers::make_refact_http_server(app);

        let (status, response) =
            json_request(router, post_json("/v1/privacy/policy", policy("**/.env"))).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["policy"]["zones"][0]["name"], "secrets");
        let saved = tokio::fs::read_to_string(&path).await.unwrap();
        let saved: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert_eq!(saved["privacy_rules"]["zones"][0]["name"], "secrets");
        let mut backups = tokio::fs::read_dir(config.path()).await.unwrap();
        let mut backup_paths = Vec::new();
        while let Some(entry) = backups.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("privacy.yaml.corrupt-") {
                backup_paths.push(entry.path());
            }
        }
        assert_eq!(backup_paths.len(), 1);
        assert_eq!(
            tokio::fs::read_to_string(&backup_paths[0]).await.unwrap(),
            malformed
        );
    }

    #[tokio::test]
    async fn privacy_status_reports_invalid_configuration() {
        let (_cache, config, app) = test_app().await;
        tokio::fs::write(config.path().join("privacy.yaml"), "privacy_rules: [")
            .await
            .unwrap();
        crate::privacy::reload_privacy(app.gcx.clone()).await.unwrap();
        assert!(app
            .gcx
            .privacy_policy_load
            .read()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("failed to parse"));
        let response = serde_json::to_value(privacy_status_projection(&app)).unwrap();
        assert_eq!(response["platform"], std::env::consts::OS);
        assert_eq!(response["config_error"], "Privacy policy is invalid or unreadable");
    }
}
