use axum::extract::Query;
use axum::response::Json;
use axum::extract::State;
use hyper::StatusCode;
use serde::Deserialize;
use serde_json::json;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::ext::{skill_sources::SourceContext, skill_update};
use crate::ext::skill_catalogs::{discover_skill_catalogs, SkillCatalogError};
use refact_skills::catalog_service::CatalogInputError;
use crate::ext::extensions_marketplace::{
    ApproveSkillRequest, StageSkillRequest, MarketplaceKind, approve_skill, stage_skill,
    list_marketplace_items,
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
) -> Result<Json<serde_json::Value>, (StatusCode, &'static str)> {
    discover_skill_catalogs(
        &app.paths.config_dir,
        params.q.as_deref(),
        params.provider.as_deref(),
    )
    .await
    .map(|results| {
        fn hit(hit: &refact_skills::catalog_service::CatalogHit) -> serde_json::Value {
            let mut value = json!(hit);
            if hit.item.resolution.is_some() {
                value["catalog_id"] =
                    json!(refact_skills::search::SearchCandidate::catalog(hit).candidate_key());
            }
            value
        }
        let mut value = json!(&results);
        value["groups"] = json!(results
            .groups
            .iter()
            .map(|group| json!({
                "primary": hit(&group.primary),
                "alternatives": group.alternatives.iter().map(hit).collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>());
        Json(value)
    })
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
    pub chat_id: Option<String>,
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
    let (scope, project) = if let Some(chat_id) = req.chat_id {
        let (_, scope, project) = crate::ext::temporary_skills::target(&app, &chat_id)
            .await
            .map_err(|err| ScratchError::new(StatusCode::BAD_REQUEST, err))?;
        (scope, project)
    } else {
        let project = crate::files_correction::get_project_dirs(app.gcx.clone())
            .await
            .into_iter()
            .next()
            .unwrap_or_default();
        (None, project)
    };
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
        crate::ext::extensions_marketplace::installed_skill_scopes(&app, scope.as_ref()).await;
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
        "source": resolved.locator, "source_label": resolved.review_origin, "catalog_id": resolved.catalog_id, "provider": resolved.provider,
        "version": resolved.version, "verification": "pack_validated_not_trusted"}),
    ))
}

pub(crate) async fn handle_v1_skills_marketplace_stage(
    State(app): State<AppState>,
    Json(req): Json<StageSkillRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let staged = stage_skill(app, req).await.map_err(|e| {
        let status = if e == "destination already exists" {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        };
        ScratchError::new(status, e)
    })?;
    Ok(Json(json!(staged)))
}

pub(crate) async fn handle_v1_skills_marketplace_install(
    State(app): State<AppState>,
    Json(req): Json<ApproveSkillRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let installed = approve_skill(app, req)
        .await
        .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
    Ok(Json(json!(installed)))
}

pub(crate) async fn skill_update_stage(
    State(app): State<AppState>,
    Json(req): Json<skill_update::UpdateRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    use crate::ext::config_dirs::{get_skill_roots, CommandSource};
    use refact_skills::provenance::{InstallScope, InstalledSkillId};
    InstalledSkillId::new(req.scope, &req.skill_id)
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let project = if req.scope == InstallScope::Local {
        // The Skills list presents resolver winners, which can come from any open
        // project. Do not update a same-named pack in a different project.
        let roots = get_skill_roots(app.clone(), None).await;
        let resolution = refact_skills::resolve_skills(&roots).await;
        match resolution
            .winners
            .get(&req.skill_id)
            .map(|skill| &skill.full.index.source)
        {
            Some(CommandSource::ProjectRefact(project)) => project.clone(),
            _ => return Ok(Json(json!(skill_update::UpdateStatus::NoTrackedSource))),
        }
    } else {
        crate::files_correction::get_active_project_path(app.gcx.clone())
            .await
            .unwrap_or_default()
    };
    let target = skill_update::target(&app, &project, req)
        .await
        .map_err(|e| ScratchError::new(StatusCode::BAD_REQUEST, e))?;
    let result = match target {
        Some(target) => target
            .stage(SourceContext {
                app: &app,
                project: &project,
                network: true,
                model: None,
            })
            .await
            .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?,
        None => skill_update::UpdateStatus::NoTrackedSource,
    };
    Ok(Json(json!(result)))
}

pub(crate) async fn skill_update_decide(
    State(app): State<AppState>,
    Json(req): Json<SkillUpdateDecision>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let result = skill_update::decide(
        &app,
        ApproveSkillRequest {
            stage_id: req.stage_id,
            digest: req.digest,
        },
        req.confirmed,
    )
    .await
    .map_err(|e| ScratchError::new(StatusCode::CONFLICT, e))?;
    Ok(Json(json!(result)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SkillUpdateDecision {
    stage_id: uuid::Uuid,
    digest: String,
    confirmed: bool,
}

use crate::ext::temporary_skills as temporary;
use axum::extract::Path;

pub(crate) async fn temporary_list(
    State(app): State<AppState>,
    Path(chat): Path<String>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let result = temporary::list_for_user(&app, &chat)
        .await
        .map_err(temporary_error)?;
    Ok(Json(json!(result)))
}

pub(crate) async fn temporary_stage(
    State(app): State<AppState>,
    Path(chat): Path<String>,
    Json(req): Json<temporary::EnableRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let review = temporary::stage_for_user(&app, &chat, req)
        .await
        .map_err(temporary_error)?;
    Ok(Json(json!(review)))
}

pub(crate) async fn temporary_enable(
    State(app): State<AppState>,
    Path(chat): Path<String>,
    Json(req): Json<temporary::Approval>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let result = temporary::enable_for_user(&app, &chat, req)
        .await
        .map_err(temporary_error)?;
    Ok(Json(json!(result)))
}

pub(crate) async fn temporary_stage_save(
    State(app): State<AppState>,
    Path(chat): Path<String>,
    Json(req): Json<temporary::Approval>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let review = temporary::stage_save(&app, &chat, req)
        .await
        .map_err(temporary_error)?;
    Ok(Json(json!(review)))
}

pub(crate) async fn temporary_save(
    State(app): State<AppState>,
    Path(chat): Path<String>,
    Json(req): Json<temporary::Approval>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let result = tokio::spawn(async move { temporary::save(&app, &chat, req).await })
        .await
        .map_err(|_| temporary_error("Skill save did not complete".into()))?
        .map_err(temporary_error)?;
    Ok(Json(json!(result)))
}

pub(crate) async fn temporary_tools(
    State(app): State<AppState>,
    Path(chat): Path<String>,
    Json(req): Json<temporary::Approval>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let result = temporary::authorize_tools(&app, &chat, req)
        .await
        .map_err(temporary_error)?;
    Ok(Json(json!(result)))
}

fn temporary_error(error: String) -> ScratchError {
    ScratchError::new(StatusCode::CONFLICT, error)
}
