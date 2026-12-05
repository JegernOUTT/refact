use axum::extract::Query;
use axum::response::Json;
use axum::extract::State;
use hyper::StatusCode;
use serde::Deserialize;
use serde_json::json;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::ext::skill_catalogs::{discover_skill_catalogs, SkillCatalogError};
use refact_skills::catalog_service::{CatalogInputError, CatalogResults};
use crate::ext::extensions_marketplace::{
    InstallMarketplaceItemRequest, InstallSourceSkillRequest, MarketplaceKind,
    install_marketplace_item, install_source_skill, list_marketplace_items,
};

#[derive(Debug, Deserialize)]
pub struct SkillsMarketplaceQuery {
    pub source: Option<String>,
    pub q: Option<String>,
}

pub async fn handle_v1_skills_marketplace_get(
    State(app): State<AppState>,
    Query(params): Query<SkillsMarketplaceQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (items, sources) = list_marketplace_items(app.clone(), MarketplaceKind::Skill)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let q = params.q.unwrap_or_default().to_lowercase();
    let source = params.source.as_deref();
    let filtered: Vec<_> = items
        .into_iter()
        .filter(|item| {
            let source_ok = source.map(|s| item.source_id == s).unwrap_or(true);
            let q_ok = q.is_empty()
                || item.name.to_lowercase().contains(&q)
                || item.description.to_lowercase().contains(&q)
                || item.tags.iter().any(|tag| tag.to_lowercase().contains(&q));
            source_ok && q_ok
        })
        .collect();
    Ok(Json(json!({
        "items": filtered,
        "sources": sources,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SkillCatalogQuery {
    pub provider: Option<String>,
    pub q: Option<String>,
}

pub async fn handle_v1_skill_catalogs_get(
    State(app): State<AppState>,
    Query(params): Query<SkillCatalogQuery>,
) -> Result<Json<CatalogResults>, (StatusCode, &'static str)> {
    discover_skill_catalogs(
        &app.paths.config_dir,
        params.q.as_deref(),
        params.provider.as_deref(),
    )
    .await
    .map(Json)
    .map_err(|error| match error {
        SkillCatalogError::Input(CatalogInputError::InvalidQuery) => {
            (StatusCode::BAD_REQUEST, "Invalid skill catalog query")
        }
        SkillCatalogError::Input(CatalogInputError::UnknownProvider) => {
            (StatusCode::BAD_REQUEST, "Unknown skill catalog provider")
        }
        SkillCatalogError::Configuration => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid local skill_catalogs.json configuration",
        ),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectSkillSourceRequest {
    pub source: String,
    pub git_ref: Option<String>,
    pub path: Option<String>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    #[serde(default)]
    pub allow_network: bool,
}

pub async fn handle_v1_skill_source_inspect(
    State(app): State<AppState>,
    Json(req): Json<InspectSkillSourceRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let offset = req.offset.unwrap_or_default();
    let limit = req.limit.unwrap_or(8);
    if offset >= refact_skills::pack_source::MAX_PACKS
        || !(1..=refact_skills::pack_source::MAX_PAGE_SIZE).contains(&limit)
    {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "Invalid inspection page".to_owned(),
        ));
    }
    let project = crate::files_correction::get_project_dirs(app.gcx.clone())
        .await
        .into_iter()
        .next()
        .unwrap_or_default();
    let resolved = crate::ext::skill_sources::resolve_request(
        &app,
        &project,
        req.source,
        req.git_ref,
        req.path,
        req.allow_network,
    )
    .await
    .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
    let installed =
        crate::ext::extensions_marketplace::installed_scopes_by_kind(app, MarketplaceKind::Skill)
            .await
            .map_err(|e| ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let total = resolved.packs.len();
    let results: Vec<_> = resolved
        .packs
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|pack| {
            let scopes = installed.get(&pack.metadata.name);
            let mut result = json!(pack.metadata);
            result["installed"] = json!(scopes.is_some());
            result["installed_scopes"] = json!(scopes.cloned().unwrap_or_default());
            result
        })
        .collect();
    Ok(Json(
        json!({"results": results, "next_offset": (offset + limit < total).then_some(offset + limit),
        "source": resolved.locator, "catalog_id": resolved.catalog_id, "provider": resolved.provider,
        "version": resolved.version, "verification": "pack_validated_not_trusted"}),
    ))
}

pub async fn handle_v1_skills_marketplace_install(
    State(app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Json<serde_json::Value>, ScratchError> {
    if serde_json::from_slice::<serde_json::Value>(&body_bytes)
        .ok()
        .is_some_and(|body| body.get("source").is_some())
    {
        let req =
            serde_json::from_slice::<InstallSourceSkillRequest>(&body_bytes).map_err(|_| {
                ScratchError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid exact-source installation request".to_owned(),
                )
            })?;
        let installed = install_source_skill(app, req)
            .await
            .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
        return Ok(Json(json!(installed)));
    }
    let req = serde_json::from_slice::<InstallMarketplaceItemRequest>(&body_bytes)
        .map_err(|e| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, format!("JSON: {}", e)))?;
    let installed = install_marketplace_item(app, MarketplaceKind::Skill, req)
        .await
        .map_err(|e| {
            let status = if e.contains("not found") {
                StatusCode::NOT_FOUND
            } else if e.contains("invalid scope") || e.contains("no project root") {
                StatusCode::BAD_REQUEST
            } else if e.contains("already exists") || e.contains("destination already exists") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            ScratchError::new(status, e)
        })?;
    Ok(Json(json!(installed)))
}
