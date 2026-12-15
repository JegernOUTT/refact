use std::borrow::Cow;

use axum::extract::{DefaultBodyLimit, Path as RoutePath, Query, State};
use axum::extract::rejection::JsonRejection;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Extension, Json, Router};
use refact_runtime_api::caller::MultiUserMode;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::http::multiuser::RequestIdentity;
use crate::http::resource_guard::workspace_catalog::{RecordScope, References, Scope};

mod layout;
mod store;
#[cfg(test)]
mod tests;

use layout::{valid_id, Layout, Object};
use store::{unavailable, Catalog, LockedCatalog, Record};

const DEFAULT_ID: &str = "default";
const DEFAULT_NAME: &str = "Default";
const MAX_REVISION: u64 = (1 << 53) - 1;
const BAD_REQUEST: StatusCode = StatusCode::BAD_REQUEST;
const DENIED: StatusCode = StatusCode::FORBIDDEN;
const CONFLICT: StatusCode = StatusCode::CONFLICT;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    id: String,
    name: String,
    revision: u64,
    layout: Object<Layout>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Save {
    revision: u64,
    name: String,
    layout: Object<Layout>,
    #[serde(default, deserialize_with = "parse_projection")]
    projection: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    revision: u64,
    #[serde(default, deserialize_with = "parse_projection")]
    projection: Option<String>,
}

fn parse_projection<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Serialize)]
struct ListedWorkspace<'a> {
    id: &'a str,
    name: &'a str,
    revision: u64,
    layout: Cow<'a, Object<Layout>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Listing<'a> {
    workspaces: Vec<ListedWorkspace<'a>>,
    #[serde(skip_serializing_if = "is_false")]
    default_unavailable: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn workspace_owner(identity: &RequestIdentity) -> Result<Option<&str>, StatusCode> {
    match identity.mode {
        MultiUserMode::Off => Ok(None),
        MultiUserMode::On => Ok(Some(identity.account().ok_or(DENIED)?.id().as_str())),
    }
}

impl Record {
    fn in_catalog_for(&self, owner: Option<&str>) -> bool {
        self.workspace.0.id != DEFAULT_ID || self.creator.as_deref() == owner
    }
}

fn valid_name(id: &str, name: &str) -> bool {
    name == name.trim()
        && !name.is_empty()
        && name.encode_utf16().count() <= 64
        && !name.chars().any(char::is_control)
        && if id == DEFAULT_ID {
            name == DEFAULT_NAME
        } else {
            !name.eq_ignore_ascii_case(DEFAULT_NAME)
        }
}

fn record_scope<'a>(record: &'a Record, references: &'a References) -> RecordScope<'a> {
    RecordScope {
        creator: record.creator.as_deref(),
        references,
    }
}

fn parse_json<T>(body: Result<Json<Object<T>>, JsonRejection>) -> Result<T, StatusCode> {
    body.map(|Json(Object(input))| input)
        .map_err(|error| match error.status() {
            StatusCode::UNPROCESSABLE_ENTITY => BAD_REQUEST,
            status => status,
        })
}

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/workspaces", get(list))
        .route("/workspaces/:workspace_id", put(save).delete(delete))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(axum::middleware::from_fn(no_store))
}

async fn no_store<B>(request: axum::http::Request<B>, next: axum::middleware::Next<B>) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    response
}

async fn revalidate(app: &AppState, identity: &RequestIdentity) -> Result<(), StatusCode> {
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    if identity
        .root
        .as_ref()
        .is_none_or(|root| roots.as_slice() != std::slice::from_ref(root))
        || !identity.revalidate().await
    {
        return Err(DENIED);
    }
    Ok(())
}

fn projected_layout(
    layout: &Object<Layout>,
    refs: &References,
    scope: &Scope,
) -> Result<Option<(Object<Layout>, String)>, StatusCode> {
    if !scope.has_unavailable_files(refs) {
        return Ok(None);
    }
    let visible = Object(layout.0.project_files(|path| scope.file_unavailable(path)));
    let bytes = serde_json::to_vec(&visible).map_err(unavailable)?;
    let projection = format!("{:x}", Sha256::digest(bytes));
    Ok(Some((visible, projection)))
}

fn require_projection(
    record: &Record,
    refs: &References,
    scope: &Scope,
    supplied: Option<&str>,
) -> Result<(), StatusCode> {
    let current = projected_layout(&record.workspace.0.layout, refs, scope)?;
    if current.as_ref().map(|(_, hash)| hash.as_str()) == supplied {
        Ok(())
    } else {
        Err(CONFLICT)
    }
}

async fn list(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let root = identity.root.clone().ok_or(DENIED)?;
    let owner = workspace_owner(&identity)?;
    let Catalog {
        mut records, ..
    } = tokio::task::spawn_blocking({
        let root = root.clone();
        move || store::snapshot(&root)
    })
    .await
    .map_err(unavailable)?
    .map_err(unavailable)?;
    records.retain(|Object(record)| record.in_catalog_for(owner));
    let references = records
        .iter()
        .map(|Object(record)| refs(record))
        .collect::<Result<Vec<_>, _>>()?;
    let scope = Scope::load(&app, &identity, &root, &references, false).await?;
    let mut listing = Listing {
        workspaces: Vec::new(),
        default_unavailable: false,
    };
    for (Object(record), refs) in records.iter().zip(&references) {
        let scope_for_record = record_scope(record, refs);
        let allowed = scope.allows(&scope_for_record);
        if record.workspace.0.id == DEFAULT_ID {
            listing.default_unavailable = !allowed;
        }
        if allowed {
            let row = &record.workspace.0;
            let (layout, projection) = match projected_layout(&row.layout, refs, &scope)? {
                Some((layout, hash)) => (Cow::Owned(layout), Some(hash)),
                None => (Cow::Borrowed(&row.layout), None),
            };
            listing.workspaces.push(ListedWorkspace {
                id: &row.id,
                name: &row.name,
                revision: row.revision,
                layout,
                projection,
            });
        }
    }
    revalidate(&app, &identity).await?;
    let mut hash = Sha256::new();
    hash.update(b"refact-workspaces-v2\0");
    hash.update(identity.principal_id());
    hash.update([0]);
    hash.update(owner.unwrap_or_default());
    hash.update([0]);
    if let Some(project) = &identity.project {
        hash.update(project.as_str());
    }
    hash.update([u8::from(listing.default_unavailable)]);
    for item in &listing.workspaces {
        hash.update(item.id.as_bytes());
        hash.update([0]);
        hash.update(item.revision.to_be_bytes());
        if let Some(projection) = &item.projection {
            hash.update([1]);
            hash.update(projection.as_bytes());
        } else {
            hash.update([0]);
        }
    }
    let etag = format!("\"{:x}\"", hash.finalize());
    let unchanged = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == etag || tag.strip_prefix("W/") == Some(etag.as_str()));
    let response = if unchanged {
        (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response()
    } else {
        ([(header::ETAG, etag)], Json(listing)).into_response()
    };
    Ok(response)
}

async fn locked(identity: &RequestIdentity) -> Result<(LockedCatalog, Catalog), StatusCode> {
    let root = identity.root.clone().ok_or(DENIED)?;
    LockedCatalog::acquire(root).await
}

fn refs(record: &Record) -> Result<References, StatusCode> {
    record
        .workspace
        .0
        .layout
        .0
        .references()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

async fn save(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    RoutePath(id): RoutePath<String>,
    body: Result<Json<Object<Save>>, JsonRejection>,
) -> Result<Json<Workspace>, StatusCode> {
    let Save {
        revision,
        name,
        layout,
        projection,
    } = parse_json(body)?;
    let name = name
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .to_owned();
    if id != DEFAULT_ID && name.eq_ignore_ascii_case(DEFAULT_NAME) {
        return Err(CONFLICT);
    }
    if !valid_id(&id) || !valid_name(&id, &name) || revision > MAX_REVISION {
        return Err(BAD_REQUEST);
    }
    let owner = workspace_owner(&identity)?;
    let proposed_refs = layout.0.references().ok_or(BAD_REQUEST)?;
    let (locker, mut catalog) = locked(&identity).await?;
    let index = catalog
        .records
        .iter()
        .position(|Object(row)| row.workspace.0.id == id && row.in_catalog_for(owner));
    let current = index.map(|index| &catalog.records[index].0);
    let old_refs = current.map(refs).transpose()?;
    let root = identity.root.as_deref().ok_or(DENIED)?;
    let scope = Scope::load(
        &app,
        &identity,
        root,
        old_refs.iter().chain([&proposed_refs]),
        current.is_some() && id != DEFAULT_ID,
    )
    .await?;
    let old_scope = current
        .zip(old_refs.as_ref())
        .map(|(record, refs)| record_scope(record, refs));
    if old_scope.as_ref().is_some_and(|old| !scope.allows(old)) {
        return Err(DENIED);
    }
    let matches_revision = current.map(|row| row.workspace.0.revision).unwrap_or(0) == revision;
    if !matches_revision || catalog.retired.contains(&id) || revision == MAX_REVISION {
        return Err(CONFLICT);
    }
    let creator = current.map_or_else(|| owner.map(str::to_owned), |row| row.creator.clone());
    let next = Record {
        workspace: Object(Workspace {
            id,
            name,
            revision: revision + 1,
            layout,
        }),
        creator,
    };
    let proposed = record_scope(&next, &proposed_refs);
    if !scope.allows(&proposed) || scope.has_unavailable_files(&proposed_refs) {
        return Err(DENIED);
    }
    if old_scope.is_some_and(|old| !scope.preserves(&old, &proposed)) {
        return Err(DENIED);
    }
    if let Some((record, refs)) = current.zip(old_refs.as_ref()) {
        require_projection(record, refs, &scope, projection.as_deref())?;
    }
    let name_key = next.workspace.0.name.to_lowercase();
    if next.workspace.0.id != DEFAULT_ID
        && catalog
            .records
            .iter()
            .enumerate()
            .any(|(i, row)| Some(i) != index && row.0.workspace.0.name.to_lowercase() == name_key)
    {
        return Err(CONFLICT);
    }
    let index = index.unwrap_or(catalog.records.len());
    if index == catalog.records.len() {
        catalog.records.push(Object(next));
    } else {
        catalog.records[index] = Object(next);
    }
    revalidate(&app, &identity).await?;
    tokio::task::spawn_blocking(move || {
        locker.publish(&catalog)?;
        Ok(Json(catalog.records.swap_remove(index).0.workspace.0))
    })
    .await
    .map_err(unavailable)?
}

async fn delete(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    RoutePath(id): RoutePath<String>,
    Query(query): Query<Delete>,
) -> Result<StatusCode, StatusCode> {
    if !valid_id(&id) || query.revision > MAX_REVISION {
        return Err(BAD_REQUEST);
    }
    if id == DEFAULT_ID {
        return Err(DENIED);
    }
    let (locker, mut catalog) = locked(&identity).await?;
    let index = catalog
        .records
        .iter()
        .position(|row| row.0.workspace.0.id == id)
        .ok_or(CONFLICT)?;
    let current = &catalog.records[index].0;
    let current_refs = refs(current)?;
    let root = identity.root.as_deref().ok_or(DENIED)?;
    let scope = Scope::load(&app, &identity, root, [&current_refs], false).await?;
    if !scope.allows(&record_scope(current, &current_refs)) {
        return Err(DENIED);
    }
    if current.workspace.0.revision != query.revision {
        return Err(CONFLICT);
    }
    require_projection(current, &current_refs, &scope, query.projection.as_deref())?;
    catalog.records.remove(index);
    catalog.retired.insert(id);
    revalidate(&app, &identity).await?;
    tokio::task::spawn_blocking(move || locker.publish(&catalog))
        .await
        .map_err(unavailable)??;
    Ok(StatusCode::NO_CONTENT)
}
