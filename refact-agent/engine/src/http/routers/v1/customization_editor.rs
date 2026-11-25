use axum::extract::Path;
use axum::response::Result;
use axum::extract::State;
use hyper::{Body, Response, StatusCode};
use serde::{Deserialize, Serialize};

use std::sync::Arc;
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;

use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::custom_error::ScratchError;
use crate::files_correction::get_project_dirs;
use crate::yaml_configs::customization_registry::{
    load_merged_registry, invalidate_all_registry_caches, ConfigScope,
};

use crate::yaml_configs::customization_types::ProjectRegistry;
use crate::buddy::drafts::{draft_kind_str, DraftTarget, DraftValidationError};
use crate::buddy::types::DraftKind;

fn json_error(status: StatusCode, msg: &str) -> Result<Response<Body>, ScratchError> {
    let body = serde_json::json!({"error": msg});
    let body_str = serde_json::to_string(&body)
        .unwrap_or_else(|_| r#"{"error":"serialization error"}"#.to_string());
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(body_str))
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn json_response<T: Serialize>(
    status: StatusCode,
    data: &T,
) -> Result<Response<Body>, ScratchError> {
    let body_str = serde_json::to_string(data).map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("JSON serialization error: {}", e),
        )
    })?;
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Body::from(body_str))
        .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn draft_error_response(err: DraftValidationError) -> Result<Response<Body>, ScratchError> {
    match err {
        DraftValidationError::NotFound => json_error(StatusCode::NOT_FOUND, "draft_not_found"),
        DraftValidationError::KindMismatch {
            expected,
            actual,
        } => json_error(
            StatusCode::CONFLICT,
            &format!(
                "draft_kind_mismatch: expected {}, got {}",
                draft_kind_str(&expected),
                draft_kind_str(&actual)
            ),
        ),
        DraftValidationError::TargetMismatch {
            expected,
            actual,
        } => json_error(
            StatusCode::CONFLICT,
            &format!(
                "draft_target_mismatch: expected {}, got {}",
                expected, actual
            ),
        ),
        DraftValidationError::Parse(err) => json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("draft_parse_failed: {}", err),
        ),
    }
}

async fn validate_draft_for_target(
    gcx: Arc<GlobalContext>,
    draft_id: &str,
    expected_kind: DraftKind,
    target_id: &str,
) -> std::result::Result<(), DraftValidationError> {
    let buddy_arc = gcx.buddy.clone();
    let lock = buddy_arc.lock().await;
    let Some(svc) = lock.as_ref() else {
        return Err(DraftValidationError::NotFound);
    };
    svc.draft_store
        .get_validated(draft_id, expected_kind, DraftTarget::Id(target_id))
        .map(|_| ())
}

async fn consume_draft_for_target(
    gcx: Arc<GlobalContext>,
    draft_id: &str,
    expected_kind: DraftKind,
    target_id: &str,
) -> std::result::Result<ConsumedDraft, DraftValidationError> {
    let buddy_arc = gcx.buddy.clone();
    let mut lock = buddy_arc.lock().await;
    let Some(svc) = lock.as_mut() else {
        return Err(DraftValidationError::NotFound);
    };
    svc.consume_validated_draft(draft_id, expected_kind, DraftTarget::Id(target_id))
        .map(|d| ConsumedDraft {
            draft_id: d.id,
        })
}

async fn invalidate_registry_cache(gcx: Arc<GlobalContext>, scope: ConfigScope) {
    match scope {
        ConfigScope::Global => {
            invalidate_all_registry_caches(gcx).await;
        }
        ConfigScope::Local => {
            invalidate_all_registry_caches(gcx).await;
        }
    }
}

fn normalize_kind(kind: &str) -> &str {
    if kind == "delegates" {
        "subagents"
    } else {
        kind
    }
}

fn customization_kind_to_draft_kind(kind: &str) -> Option<DraftKind> {
    match normalize_kind(kind) {
        "modes" => Some(DraftKind::Mode),
        "subagents" => Some(DraftKind::Delegate),
        _ => None,
    }
}

#[derive(Serialize)]
struct DraftMetadata {
    draft_id: String,
    kind: String,
    title: String,
    explanation: String,
    source_opportunity_id: Option<String>,
    expires_at: String,
}

#[derive(Serialize)]
struct DraftConfigResponse {
    data: serde_json::Value,
    draft_metadata: DraftMetadata,
}

#[derive(Serialize)]
pub struct ConsumedDraft {
    pub draft_id: String,
}

#[derive(Default, Serialize)]
pub(crate) struct RegistrySummary {
    modes: Vec<ConfigItem>,
    subagents: Vec<ConfigItem>,
    toolbox_commands: Vec<ConfigItem>,
    code_lens: Vec<ConfigItem>,
    error_count: usize,
    has_project_root: bool,
    project_revision: Option<String>,
}

#[derive(Serialize)]
struct ConfigItem {
    id: String,
    kind: &'static str,
    title: String,
    specific: bool,
    scope: &'static str,
    global_revision: Option<String>,
    local_revision: Option<String>,
}

#[derive(Serialize)]
pub struct ErrorItem {
    pub file_path: String,
    pub error: String,
}

fn revision_hasher() -> impl std::hash::Hasher {
    use std::hash::{BuildHasher, RandomState};
    static KEY: std::sync::OnceLock<RandomState> = std::sync::OnceLock::new();
    KEY.get_or_init(RandomState::new).build_hasher()
}

fn project_revision(root: &std::path::Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut digest = revision_hasher();
    root.hash(&mut digest);
    format!("{:016x}", digest.finish())
}

fn local_destination_matches(
    root: Option<&std::path::Path>,
    expected: Option<&str>,
    scope: ConfigScope,
) -> bool {
    match (scope, expected) {
        (ConfigScope::Local, Some(expected)) => {
            root.is_some_and(|root| project_revision(root) == expected)
        }
        _ => true,
    }
}

fn file_revision(metadata: &std::fs::Metadata) -> String {
    use std::hash::{Hash, Hasher};
    let mut digest = revision_hasher();
    metadata.modified().ok().hash(&mut digest);
    metadata.len().hash(&mut digest);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.dev().hash(&mut digest);
        metadata.ino().hash(&mut digest);
        metadata.ctime().hash(&mut digest);
        metadata.ctime_nsec().hash(&mut digest);
    }
    format!("{:016x}", digest.finish())
}

pub(crate) fn registry_summary(
    registry: &ProjectRegistry,
    config_dir: &std::path::Path,
    project_root: Option<&std::path::Path>,
) -> RegistrySummary {
    let revision = project_root.map(project_revision);
    let local_refact_dir = project_root.map(|path| path.join(".refact"));
    let make_config_item =
        |id: &str, kind: &'static str, title: &str, specific: bool| -> ConfigItem {
            let revision = |dir: &std::path::Path| {
                if validate_id(id).is_err() {
                    return None;
                }
                std::fs::metadata(dir.join(kind).join(format!("{id}.yaml")))
                    .ok()
                    .filter(std::fs::Metadata::is_file)
                    .as_ref()
                    .map(file_revision)
            };
            let global_revision = revision(config_dir);
            let local_revision = local_refact_dir.as_deref().and_then(revision);
            ConfigItem {
                id: id.to_owned(),
                kind,
                title: title.chars().take(256).collect(),
                specific,
                scope: if local_revision.is_some() {
                    "local"
                } else {
                    "global"
                },
                global_revision,
                local_revision,
            }
        };

    let mut modes: Vec<_> = Vec::new();
    let mut seen_mode_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for m in registry.modes.values() {
        if seen_mode_ids.insert(m.id.clone()) {
            modes.push(make_config_item(
                &m.id,
                "modes",
                if m.title.is_empty() { &m.id } else { &m.title },
                m.specific,
            ));
        }
    }

    for m in &registry.mode_overrides {
        if seen_mode_ids.insert(m.id.clone()) {
            modes.push(make_config_item(
                &m.id,
                "modes",
                if m.title.is_empty() { &m.id } else { &m.title },
                m.specific,
            ));
        }
    }

    modes.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));

    let mut subagents: Vec<_> = registry
        .subagents
        .values()
        .map(|s| {
            make_config_item(
                &s.id,
                "subagents",
                if s.title.is_empty() { &s.id } else { &s.title },
                s.specific,
            )
        })
        .collect();
    subagents.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));

    let mut toolbox_commands: Vec<_> = registry
        .toolbox_commands
        .values()
        .map(|t| make_config_item(&t.id, "toolbox_commands", &t.id, false))
        .collect();
    toolbox_commands.sort_by(|a, b| a.id.cmp(&b.id));

    let mut code_lens: Vec<_> = registry
        .code_lens
        .values()
        .map(|c| {
            make_config_item(
                &c.id,
                "code_lens",
                if c.label.is_empty() { &c.id } else { &c.label },
                false,
            )
        })
        .collect();
    code_lens.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));

    RegistrySummary {
        modes,
        subagents,
        toolbox_commands,
        code_lens,
        error_count: registry.errors.len(),
        has_project_root: project_root.is_some(),
        project_revision: revision,
    }
}

#[derive(Deserialize)]
pub struct GetConfigQuery {
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub draft_id: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub project_revision: Option<String>,
}

#[derive(Serialize)]
pub struct ConfigDetailResponse {
    pub config: serde_json::Value,
    pub file_path: String,
    pub raw_yaml: String,
    pub scope: String,
    pub revision: String,
    pub version: String,
}

pub async fn handle_v1_customization_get(
    State(app): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<GetConfigQuery>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    if let Err(e) = validate_kind(&kind) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    if let Err(e) = validate_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    let storage_kind = normalize_kind(&kind).to_string();

    if let Some(ref draft_id) = query.draft_id {
        let Some(expected_kind) = customization_kind_to_draft_kind(&kind) else {
            return json_error(StatusCode::BAD_REQUEST, "drafts_not_supported_for_kind");
        };
        let draft_data = {
            let buddy_arc = gcx.buddy.clone();
            let lock = buddy_arc.lock().await;
            match lock.as_ref() {
                Some(svc) => match svc.draft_store.get_validated(
                    draft_id,
                    expected_kind,
                    DraftTarget::Id(&id),
                ) {
                    Ok(draft) => Ok((
                        draft.id.clone(),
                        draft.kind,
                        draft.title.clone(),
                        draft.explanation.clone(),
                        draft.expires_at,
                        draft.yaml_or_json.clone(),
                    )),
                    Err(err) => Err(err),
                },
                None => Err(DraftValidationError::NotFound),
            }
        };
        return match draft_data {
            Err(err) => draft_error_response(err),
            Ok((did, dkind, title, explanation, expires_at, yaml_or_json)) => {
                let data: serde_json::Value = match serde_yaml::from_str(&yaml_or_json) {
                    Ok(v) => v,
                    Err(e) => {
                        return json_error(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            &format!("draft_parse_failed: {}", e),
                        )
                    }
                };
                json_response(
                    StatusCode::OK,
                    &DraftConfigResponse {
                        data,
                        draft_metadata: DraftMetadata {
                            draft_id: did,
                            kind: draft_kind_str(&dkind).to_string(),
                            title,
                            explanation,
                            source_opportunity_id: None,
                            expires_at: expires_at.to_rfc3339(),
                        },
                    },
                )
            }
        };
    }

    let config_dir = gcx.config_dir.clone();
    let dirs = get_project_dirs(gcx.clone()).await;
    let project_root = dirs.first().cloned();

    let global_path = config_dir.join(&storage_kind).join(format!("{}.yaml", id));
    let local_path = project_root.as_ref().map(|p| {
        p.join(".refact")
            .join(&storage_kind)
            .join(format!("{}.yaml", id))
    });

    let (file_path, scope) = match query.scope.as_deref() {
        Some("global") => (global_path, ConfigScope::Global),
        Some("local") => match local_path {
            Some(p) => (p, ConfigScope::Local),
            None => return json_error(StatusCode::BAD_REQUEST, "no project root for local scope"),
        },
        _ => {
            if local_path.as_ref().map(|p| p.exists()).unwrap_or(false) {
                (local_path.unwrap(), ConfigScope::Local)
            } else {
                (global_path, ConfigScope::Global)
            }
        }
    };

    if !local_destination_matches(
        project_root.as_deref(),
        query.project_revision.as_deref(),
        scope,
    ) {
        return json_error(StatusCode::CONFLICT, "customization project changed");
    }
    if !file_path.exists() {
        return json_error(StatusCode::NOT_FOUND, "config not found");
    }

    let mut file = match tokio::fs::File::open(&file_path).await {
        Ok(file) => file,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let revision = match file.metadata().await {
        Ok(metadata) => file_revision(&metadata),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if query
        .revision
        .as_ref()
        .is_some_and(|expected| expected != &revision)
    {
        return json_error(
            StatusCode::CONFLICT,
            "configuration changed; reopen the file",
        );
    }
    let mut raw_yaml = String::new();
    if let Err(e) = tokio::io::AsyncReadExt::read_to_string(&mut file, &mut raw_yaml).await {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    if !file
        .metadata()
        .await
        .is_ok_and(|metadata| file_revision(&metadata) == revision)
    {
        return json_error(StatusCode::CONFLICT, "configuration changed during read");
    }

    let config: serde_json::Value = match serde_yaml::from_str(&raw_yaml) {
        Ok(v) => v,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &format!("yaml parse error: {}", e)),
    };

    let version = crate::buddy::resources::customization::digest(raw_yaml.as_bytes());
    let response = ConfigDetailResponse {
        config,
        version,
        file_path: file_path.display().to_string(),
        raw_yaml,
        revision,
        scope: match scope {
            ConfigScope::Global => "global",
            ConfigScope::Local => "local",
        }
        .to_string(),
    };

    json_response(StatusCode::OK, &response)
}

#[derive(Deserialize)]
pub struct Destination {
    revision: Option<String>,
}

#[derive(Deserialize)]
pub struct SaveConfigRequest {
    #[serde(default)]
    pub project_revision: Option<String>,
    #[serde(default)]
    pub expected_version: Option<String>,
    #[serde(default)]
    pub destination: Option<Destination>,
    pub config: serde_json::Value,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub draft_id: Option<String>,
}

#[derive(Serialize)]
pub struct SaveConfigResponse {
    pub ok: bool,
    pub file_path: String,
    pub scope: String,
    pub errors: Vec<ErrorItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consumed_draft: Option<ConsumedDraft>,
}

pub async fn handle_v1_customization_save(
    State(app): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    if let Err(e) = validate_kind(&kind) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    if let Err(e) = validate_id(&id) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    let storage_kind = normalize_kind(&kind).to_string();

    let config_dir = gcx.config_dir.clone();
    let dirs = get_project_dirs(gcx.clone()).await;
    let project_root = dirs.first().cloned();

    let request: SaveConfigRequest = match serde_json::from_slice(&body_bytes) {
        Ok(r) => r,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &e.to_string()),
    };

    if let Err(e) = validate_config(&storage_kind, &request.config, &id) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    if let Some(ref draft_id) = request.draft_id {
        let Some(expected_kind) = customization_kind_to_draft_kind(&kind) else {
            return json_error(StatusCode::BAD_REQUEST, "drafts_not_supported_for_kind");
        };
        if let Err(err) = validate_draft_for_target(gcx.clone(), draft_id, expected_kind, &id).await
        {
            return draft_error_response(err);
        }
    }

    let global_path = config_dir.join(&storage_kind).join(format!("{}.yaml", id));
    let local_path = project_root.as_ref().map(|p| {
        p.join(".refact")
            .join(&storage_kind)
            .join(format!("{}.yaml", id))
    });

    let (file_path, scope) = match request.scope.as_deref() {
        Some("global") => (global_path, ConfigScope::Global),
        Some("local") => match local_path {
            Some(p) => (p, ConfigScope::Local),
            None => return json_error(StatusCode::BAD_REQUEST, "no project root for local scope"),
        },
        _ => {
            if local_path.as_ref().map(|p| p.exists()).unwrap_or(false) {
                (local_path.unwrap(), ConfigScope::Local)
            } else if global_path.exists() {
                (global_path, ConfigScope::Global)
            } else {
                match local_path {
                    Some(p) => (p, ConfigScope::Local),
                    None => (global_path, ConfigScope::Global),
                }
            }
        }
    };

    if !local_destination_matches(
        project_root.as_deref(),
        request.project_revision.as_deref(),
        scope,
    ) {
        return json_error(StatusCode::CONFLICT, "customization project changed");
    }
    let (previous, destination_revision) = match tokio::fs::File::open(&file_path).await {
        Ok(mut file) => {
            let revision = match file.metadata().await {
                Ok(metadata) => file_revision(&metadata),
                Err(error) => {
                    return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string())
                }
            };
            let mut bytes = Vec::new();
            if let Err(error) = tokio::io::AsyncReadExt::read_to_end(&mut file, &mut bytes).await {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            }
            if !file
                .metadata()
                .await
                .is_ok_and(|metadata| file_revision(&metadata) == revision)
            {
                return json_error(StatusCode::CONFLICT, "customization version changed");
            }
            (Some(bytes), Some(revision))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    };
    if request
        .destination
        .as_ref()
        .is_some_and(|destination| destination.revision != destination_revision)
    {
        return json_error(StatusCode::CONFLICT, "customization destination changed");
    }
    if let Some(expected) = &request.expected_version {
        let actual = previous
            .as_ref()
            .map(|bytes| crate::buddy::resources::customization::digest(bytes));
        if actual.as_ref() != Some(expected) {
            return json_error(StatusCode::CONFLICT, "customization version changed");
        }
    }
    let config = match previous.as_ref() {
        Some(bytes) => {
            let original = match serde_yaml::from_slice::<serde_json::Value>(bytes) {
                Ok(value) => value,
                Err(error) => return json_error(StatusCode::BAD_REQUEST, &error.to_string()),
            };
            match crate::yaml_configs::customization_service::merge_preserving_unknown(
                &original,
                &request.config,
            ) {
                Ok(value) => value,
                Err(error) => return json_error(StatusCode::BAD_REQUEST, &error),
            }
        }
        None => request.config.clone(),
    };
    let yaml_str = match serde_yaml::to_string(&config) {
        Ok(s) => s,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!("yaml serialize error: {}", e),
            )
        }
    };

    let expected = previous
        .as_ref()
        .map(|bytes| crate::yaml_configs::customization_service::version(bytes));
    let target = file_path.clone();
    let saved = tokio::task::spawn_blocking(move || {
        crate::yaml_configs::customization_service::replace_checked(
            &target,
            expected.as_deref(),
            yaml_str.as_bytes(),
        )
    })
    .await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return json_error(
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                &error.to_string(),
            )
        }
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }

    invalidate_registry_cache(gcx.clone(), scope).await;
    let registry = load_merged_registry(&config_dir, project_root.as_deref()).await;

    let consumed_draft = if registry.errors.is_empty() {
        if let Some(ref draft_id) = request.draft_id {
            let expected_kind = customization_kind_to_draft_kind(&kind).ok_or_else(|| {
                ScratchError::new(
                    StatusCode::BAD_REQUEST,
                    "drafts_not_supported_for_kind".to_string(),
                )
            })?;
            match consume_draft_for_target(gcx.clone(), draft_id, expected_kind, &id).await {
                Ok(consumed) => Some(consumed),
                Err(err) => return draft_error_response(err),
            }
        } else {
            None
        }
    } else {
        None
    };

    let response = SaveConfigResponse {
        ok: registry.errors.is_empty(),
        file_path: file_path.display().to_string(),
        scope: match scope {
            ConfigScope::Global => "global",
            ConfigScope::Local => "local",
        }
        .to_string(),
        errors: registry
            .errors
            .iter()
            .map(|e| ErrorItem {
                file_path: e.file_path.clone(),
                error: e.error.clone(),
            })
            .collect(),
        consumed_draft,
    };

    json_response(StatusCode::OK, &response)
}

#[derive(Deserialize)]
pub struct CreateConfigRequest {
    #[serde(default)]
    pub project_revision: Option<String>,
    pub id: String,
    pub config: serde_json::Value,
    #[serde(default)]
    pub scope: Option<String>,
}

pub async fn handle_v1_customization_create(
    State(app): State<AppState>,
    Path(kind): Path<String>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    if let Err(e) = validate_kind(&kind) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }

    let request: CreateConfigRequest = match serde_json::from_slice(&body_bytes) {
        Ok(r) => r,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &e.to_string()),
    };

    if let Err(e) = validate_id(&request.id) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    let storage_kind = normalize_kind(&kind).to_string();

    let config_dir = gcx.config_dir.clone();
    let dirs = get_project_dirs(gcx.clone()).await;
    let project_root = dirs.first().cloned();

    let (file_path, scope) = match request.scope.as_deref() {
        Some("global") => (
            config_dir
                .join(&storage_kind)
                .join(format!("{}.yaml", request.id)),
            ConfigScope::Global,
        ),
        Some("local") => match &project_root {
            Some(p) => (
                p.join(".refact")
                    .join(&storage_kind)
                    .join(format!("{}.yaml", request.id)),
                ConfigScope::Local,
            ),
            None => return json_error(StatusCode::BAD_REQUEST, "no project root for local scope"),
        },
        _ => match &project_root {
            Some(p) => (
                p.join(".refact")
                    .join(&storage_kind)
                    .join(format!("{}.yaml", request.id)),
                ConfigScope::Local,
            ),
            None => (
                config_dir
                    .join(&storage_kind)
                    .join(format!("{}.yaml", request.id)),
                ConfigScope::Global,
            ),
        },
    };

    if let Err(e) = validate_config(&storage_kind, &request.config, &request.id) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }

    if !local_destination_matches(
        project_root.as_deref(),
        request.project_revision.as_deref(),
        scope,
    ) {
        return json_error(StatusCode::CONFLICT, "customization project changed");
    }
    if let Some(parent) = file_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }

    let yaml_str = match serde_yaml::to_string(&request.config) {
        Ok(s) => s,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                &format!("yaml serialize error: {}", e),
            )
        }
    };

    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file_path)
        .await
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return json_error(StatusCode::CONFLICT, "config already exists");
        }
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("write error: {}", e),
            )
        }
    };
    if let Err(e) = file.write_all(yaml_str.as_bytes()).await {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("write error: {}", e),
        );
    }

    invalidate_registry_cache(gcx.clone(), scope).await;
    let registry = load_merged_registry(&config_dir, project_root.as_deref()).await;

    let response = SaveConfigResponse {
        ok: registry.errors.is_empty(),
        file_path: file_path.display().to_string(),
        scope: match scope {
            ConfigScope::Global => "global",
            ConfigScope::Local => "local",
        }
        .to_string(),
        errors: registry
            .errors
            .iter()
            .map(|e| ErrorItem {
                file_path: e.file_path.clone(),
                error: e.error.clone(),
            })
            .collect(),
        consumed_draft: None,
    };

    json_response(StatusCode::CREATED, &response)
}

#[derive(Deserialize)]
pub struct DeleteConfigQuery {
    #[serde(default)]
    pub project_revision: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
}

#[derive(Serialize)]
pub struct DeleteConfigResponse {
    pub ok: bool,
    pub scope: String,
    pub errors: Vec<ErrorItem>,
}

pub async fn handle_v1_customization_delete(
    State(app): State<AppState>,
    Path((kind, id)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<DeleteConfigQuery>,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let (file_path, scope, project_root) =
        match customization_delete_target(gcx.clone(), &kind, &id, query.scope.as_deref()).await {
            Ok(target) => target,
            Err((status, message)) => return json_error(status, &message),
        };
    if !local_destination_matches(
        project_root.as_deref(),
        query.project_revision.as_deref(),
        scope,
    ) {
        return json_error(StatusCode::CONFLICT, "customization project changed");
    }
    if let Some(expected) = query.revision.as_deref() {
        if !tokio::fs::metadata(&file_path)
            .await
            .is_ok_and(|metadata| file_revision(&metadata) == expected)
        {
            return json_error(StatusCode::CONFLICT, "customization destination changed");
        }
    }
    match delete_customization_file(gcx, &file_path, scope, project_root.as_deref()).await {
        Ok(response) => json_response(StatusCode::OK, &response),
        Err((status, message)) => json_error(status, &message),
    }
}

/// The file `DELETE /v1/customization/:kind/:id?scope=` removes, its scope and the project root.
pub(crate) async fn customization_delete_target(
    gcx: Arc<GlobalContext>,
    kind: &str,
    id: &str,
    scope: Option<&str>,
) -> Result<(std::path::PathBuf, ConfigScope, Option<std::path::PathBuf>), (StatusCode, String)> {
    validate_kind(kind).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    validate_id(id).map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let config_dir = gcx.config_dir.clone();
    let storage_kind = normalize_kind(kind).to_string();
    let dirs = get_project_dirs(gcx.clone()).await;
    let project_root = dirs.first().cloned();

    let (file_path, scope) = match scope {
        Some("global") => (
            config_dir.join(&storage_kind).join(format!("{}.yaml", id)),
            ConfigScope::Global,
        ),
        Some("local") => match &project_root {
            Some(p) => (
                p.join(".refact")
                    .join(&storage_kind)
                    .join(format!("{}.yaml", id)),
                ConfigScope::Local,
            ),
            None => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "no project root for local scope".to_string(),
                ))
            }
        },
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "scope parameter required for delete".to_string(),
            ))
        }
    };
    Ok((file_path, scope, project_root))
}

/// Removes one customization file, invalidates the registry caches and reports registry errors.
pub(crate) async fn delete_customization_file(
    gcx: Arc<GlobalContext>,
    file_path: &std::path::Path,
    scope: ConfigScope,
    project_root: Option<&std::path::Path>,
) -> Result<DeleteConfigResponse, (StatusCode, String)> {
    if !file_path.exists() {
        return Err((StatusCode::NOT_FOUND, "config not found".to_string()));
    }

    if let Err(e) = tokio::fs::remove_file(file_path).await {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("delete error: {}", e),
        ));
    }

    let config_dir = gcx.config_dir.clone();
    invalidate_registry_cache(gcx.clone(), scope).await;
    let registry = load_merged_registry(&config_dir, project_root).await;

    Ok(DeleteConfigResponse {
        ok: true,
        scope: match scope {
            ConfigScope::Global => "global",
            ConfigScope::Local => "local",
        }
        .to_string(),
        errors: registry
            .errors
            .iter()
            .map(|e| ErrorItem {
                file_path: e.file_path.clone(),
                error: e.error.clone(),
            })
            .collect(),
    })
}

pub(crate) use crate::yaml_configs::customization_service::{
    validate_kind, validate_id, validate_config,
};
