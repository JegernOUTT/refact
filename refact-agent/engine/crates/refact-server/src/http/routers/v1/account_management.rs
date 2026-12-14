use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::middleware::{from_fn, map_response, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Extension, Json, Router};
use refact_auth_core::{
    AccountId, AccountRole, AdministrationActor, AdministrationError, InviteAccess,
    InviteAccessSummary, InviteError, InviteExpiry, InviteRole, ProjectId, UsersService,
};
use refact_lsp::http::multiuser::RequestIdentity;
use refact_lsp::http::resource_guard::{choices, ResourceChoice};
use refact_runtime_api::caller::{self, Caller, MultiUserMode};
use refact_runtime_api::resource_access::{Grant, ResourceKey};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::event_bus_core::grant_store::GrantStore;
use crate::event_bus_core::project_access::{
    NamedAccess, NamedGrant, ProjectAccess, ProjectAccessError, ProjectResources,
};

#[cfg(test)]
mod tests;

const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const DENIED: StatusCode = StatusCode::FORBIDDEN;
type Api<T> = Result<T, StatusCode>;

fn account_actions<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/users/:id", patch(change_role).delete(remove_account))
        .route("/users/:id/reset-link", post(reset_link))
        .route("/users/:id/sign-out-everywhere", post(sign_out_everywhere))
}

pub fn account_router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    account_actions()
        .route("/users", get(global_accounts))
        .route_layer(map_response(private_response))
}

pub fn router() -> Router<AppState> {
    account_actions()
        .route("/users", get(list_accounts))
        .route("/users/invites", get(list_invites).post(create_invite))
        .route("/users/invites/:id", delete(revoke_invite))
        .route("/access/users", get(list_access))
        .route("/access/users/:id", put(replace_access))
        .route("/access/items/:key", get(item_users))
        .route("/access/items/:key/users/:id", put(set_item))
        .route_layer(from_fn(require_project))
        .route_layer(map_response(private_response))
}

async fn require_project(request: Request<Body>, next: Next<Body>) -> Response {
    match request.extensions().get::<RequestIdentity>() {
        Some(identity) if identity.mode == MultiUserMode::Off => {
            StatusCode::NOT_FOUND.into_response()
        }
        Some(identity) if identity.project.is_some() && identity.root.is_some() => {
            next.run(request).await
        }
        _ => UNAVAILABLE.into_response(),
    }
}

async fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response
}

fn admin_error(error: AdministrationError) -> StatusCode {
    use AdministrationError::*;
    match error {
        Disabled | Uninitialized | UnknownAccount | Invite(InviteError::Unavailable) => {
            StatusCode::NOT_FOUND
        }
        Denied | OwnerProtected | SelfTarget | ProjectMismatch | Invite(InviteError::Disabled) => {
            DENIED
        }
        Provisional => StatusCode::CONFLICT,
        Invite(InviteError::InvalidAccess | InviteError::InvalidUses) => StatusCode::BAD_REQUEST,
        Store(_) | Reset(_) | Invite(_) => UNAVAILABLE,
    }
}

fn access_error(error: ProjectAccessError) -> StatusCode {
    match error {
        ProjectAccessError::Administration(error) => admin_error(error),
        ProjectAccessError::UnknownResource => StatusCode::NOT_FOUND,
        ProjectAccessError::RequiresReplacement => StatusCode::CONFLICT,
        ProjectAccessError::InactiveSession => DENIED,
        ProjectAccessError::PendingGrantMismatch
        | ProjectAccessError::Grants(_)
        | ProjectAccessError::Invite(_) => UNAVAILABLE,
    }
}

struct Management<'a> {
    identity: &'a RequestIdentity,
    actor: AdministrationActor<'a>,
}

impl<'a> Management<'a> {
    fn accounts(&self) -> UsersService<'a> {
        UsersService::accounts_only(&self.identity.accounts, self.actor)
    }

    fn project_users(&self) -> Api<UsersService<'a>> {
        let project = self.identity.project.as_ref().ok_or(UNAVAILABLE)?;
        Ok(UsersService::new(
            &self.identity.accounts,
            self.actor,
            project,
        ))
    }

    fn target(&self, id: &str) -> Api<AccountId> {
        self.accounts()
            .list_accounts()
            .map_err(admin_error)?
            .into_iter()
            .find(|user| user.account.id().as_str() == id)
            .map(|user| user.account.id().clone())
            .ok_or(StatusCode::NOT_FOUND)
    }
}

async fn manage<T: Send + 'static>(
    identity: RequestIdentity,
    action: impl FnOnce(Management<'_>) -> Api<T> + Send + 'static,
) -> Api<T> {
    if identity.mode != MultiUserMode::On {
        return Err(StatusCode::NOT_FOUND);
    }
    if identity.actor().is_none() || !identity.revalidate().await {
        return Err(DENIED);
    }
    tokio::task::spawn_blocking(move || {
        action(Management {
            identity: &identity,
            actor: identity.actor().ok_or(DENIED)?,
        })
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

struct Access<'a> {
    named: NamedAccess<'a>,
    choices: &'a [ResourceChoice],
    keys: &'a BTreeSet<ResourceKey>,
}

impl Access<'_> {
    fn current_grants(&self) -> Api<Vec<NamedGrant>> {
        let mut grants = self.named.snapshot().map_err(access_error)?;
        for row in &mut grants {
            if let Grant::Selected {
                keys,
            } = &mut row.grant
            {
                keys.retain(|key| self.keys.contains(key));
            }
        }
        Ok(grants)
    }

    fn item(&self, key: &ResourceKey) -> Api<&ResourceChoice> {
        self.choices
            .iter()
            .find(|item| item.key == *key)
            .ok_or(StatusCode::NOT_FOUND)
    }
}

async fn with_access<T: Send + 'static>(
    app: &AppState,
    identity: RequestIdentity,
    action: impl FnOnce(Management<'_>, Access<'_>) -> Api<T> + Send + 'static,
) -> Api<T> {
    let inventory = choices(app, &identity).await?;
    manage(identity, move |admin| {
        let root = admin.identity.root.as_deref().ok_or(UNAVAILABLE)?;
        let store = GrantStore::new(root).map_err(|_| UNAVAILABLE)?;
        let project = admin.identity.project.as_ref().ok_or(UNAVAILABLE)?;
        let service = ProjectAccess::new(&admin.identity.accounts, project, &store);
        let keys = inventory.iter().map(|item| item.key.clone()).collect();
        let named = service
            .named(
                admin.actor,
                ProjectResources {
                    project,
                    keys: &keys,
                },
            )
            .map_err(access_error)?;
        action(
            admin,
            Access {
                named,
                choices: &inventory,
                keys: &keys,
            },
        )
    })
    .await
}

fn role_name(role: AccountRole) -> &'static str {
    match role {
        AccountRole::User => "user",
        AccountRole::Admin => "admin",
    }
}

fn access_summary(access: InviteAccessSummary) -> Value {
    match access {
        InviteAccessSummary::Everything => json!({"kind": "everything"}),
        InviteAccessSummary::AllProject => json!({"kind": "all_project"}),
        InviteAccessSummary::Selected {
            chats,
            tasks,
        } => json!({"kind": "selected", "chats": chats, "tasks": tasks}),
    }
}

fn grant_summary(grant: &Grant) -> Value {
    access_summary(match grant {
        Grant::Everything {} => InviteAccessSummary::Everything,
        Grant::AllProject {} => InviteAccessSummary::AllProject,
        Grant::Selected {
            keys,
        } => {
            let chats = keys
                .iter()
                .filter(|key| matches!(key, ResourceKey::Chat(_)))
                .count();
            InviteAccessSummary::Selected {
                chats,
                tasks: keys.len() - chats,
            }
        }
    })
}

fn account_rows(
    users: UsersService<'_>,
    grants: Option<&BTreeMap<String, Value>>,
) -> Api<Json<Value>> {
    let accounts: Vec<_> = users
        .list_accounts()
        .map_err(admin_error)?
        .into_iter()
        .map(|row| {
            let account = row.account;
            let caps = row.capabilities;
            let access = grants.and_then(|grants| match account.role() {
                AccountRole::Admin => Some(access_summary(InviteAccessSummary::Everything)),
                AccountRole::User => grants.get(account.id().as_str()).cloned(),
            });
            json!({
                "id": account.id().as_str(), "username": account.username().as_str(),
                "role": role_name(account.role()), "owner": row.owner, "pending": row.provisional,
                "lastActiveAt": null, "access": access,
                "capabilities": {
                    "changeRole": caps.change_role, "resetPassword": caps.reset_password,
                    "remove": caps.remove, "manageAccess": caps.manage_access,
                    "signOutEverywhere": caps.remove && !row.provisional,
                }
            })
        })
        .collect();
    Ok(Json(json!({"accounts": accounts})))
}

async fn global_accounts(Extension(identity): Extension<RequestIdentity>) -> Api<Json<Value>> {
    manage(identity, |admin| account_rows(admin.accounts(), None)).await
}

async fn list_accounts(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
) -> Api<Json<Value>> {
    with_access(&app, identity, |admin, access| {
        let grants = access
            .current_grants()?
            .into_iter()
            .map(|row| (row.account.as_str().to_owned(), grant_summary(&row.grant)))
            .collect();
        account_rows(admin.project_users()?, Some(&grants))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleChange {
    role: String,
}

async fn change_role(
    Extension(identity): Extension<RequestIdentity>,
    Path(id): Path<String>,
    Json(body): Json<RoleChange>,
) -> Api<StatusCode> {
    manage(identity, move |admin| {
        let role = match body.role.as_str() {
            "admin" => AccountRole::Admin,
            "user" => AccountRole::User,
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        admin
            .accounts()
            .change_role(&admin.target(&id)?, role)
            .map_err(admin_error)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn remove_account(
    Extension(identity): Extension<RequestIdentity>,
    Path(id): Path<String>,
) -> Api<StatusCode> {
    manage(identity, move |admin| {
        admin
            .accounts()
            .remove_account(&admin.target(&id)?)
            .map_err(admin_error)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn reset_link(
    Extension(identity): Extension<RequestIdentity>,
    Path(id): Path<String>,
) -> Api<(StatusCode, Json<Value>)> {
    manage(identity, move |admin| {
        let reset = admin
            .accounts()
            .issue_reset_link(&admin.target(&id)?, SystemTime::now())
            .map_err(admin_error)?;
        Ok((
            StatusCode::CREATED,
            Json(json!({"code": reset.code.as_str(), "expiresAt": reset.expires_at.as_millis()})),
        ))
    })
    .await
}

async fn sign_out_everywhere(
    Extension(identity): Extension<RequestIdentity>,
    Path(id): Path<String>,
) -> Api<StatusCode> {
    manage(identity, move |admin| {
        admin
            .accounts()
            .sign_out_everywhere(&admin.target(&id)?)
            .map_err(admin_error)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn list_invites(Extension(identity): Extension<RequestIdentity>) -> Api<Json<Value>> {
    manage(identity, |admin| {
        let invites: Vec<_> = admin
            .project_users()?
            .list_invites(SystemTime::now())
            .map_err(admin_error)?
            .into_iter()
            .map(|row| {
                let invite = row.invite;
                // Only the remaining uses are stored. One left need not mean single-use.
                let left = invite.uses_left();
                let uses = (left > 1).then(|| json!({"used": 10 - left, "limit": 10}));
                let expires = invite
                    .expires_at()
                    .map_or(json!("never"), |time| json!(time.as_millis()));
                json!({
                    "id": invite.id().as_str(), "role": role_name(invite.role()),
                    "access": access_summary(row.access), "uses": uses, "expiresAt": expires,
                })
            })
            .collect();
        Ok(Json(json!({"invites": invites})))
    })
    .await
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
enum GrantInput {
    Everything {},
    #[serde(rename = "all_project")]
    AllProject {},
    Selected {
        keys: Vec<ResourceKey>,
    },
}

impl GrantInput {
    fn validate(self) -> Api<Grant> {
        match self {
            Self::Everything {} => Ok(Grant::Everything {}),
            Self::AllProject {} => Ok(Grant::AllProject {}),
            Self::Selected {
                keys,
            } => {
                let count = keys.len();
                let keys = keys.into_iter().collect::<BTreeSet<_>>();
                if keys.len() != count {
                    return Err(StatusCode::BAD_REQUEST);
                }
                Ok(Grant::Selected {
                    keys,
                })
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(
    tag = "role",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum CreateInvite {
    Admin {
        project_id: String,
        uses: u32,
        expiry: String,
    },
    User {
        project_id: String,
        uses: u32,
        expiry: String,
        access: GrantInput,
    },
}

async fn create_invite(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    Json(body): Json<CreateInvite>,
) -> Api<(StatusCode, Json<Value>)> {
    let (project, uses, expiry, role) = match body {
        CreateInvite::Admin {
            project_id,
            uses,
            expiry,
        } => (project_id, uses, expiry, InviteRole::Admin),
        CreateInvite::User {
            project_id,
            uses,
            expiry,
            access,
        } => {
            let access = match access.validate()? {
                Grant::Everything {} => InviteAccess::Everything {},
                Grant::AllProject {} => InviteAccess::AllProject {},
                Grant::Selected {
                    keys,
                } => {
                    if !keys.is_empty() {
                        let inventory = choices(&app, &identity).await?;
                        let available: BTreeSet<_> =
                            inventory.into_iter().map(|choice| choice.key).collect();
                        if !keys.is_subset(&available) {
                            return Err(StatusCode::NOT_FOUND);
                        }
                    }
                    InviteAccess::Selected {
                        keys: keys.into_iter().map(|key| key.to_string()).collect(),
                    }
                }
            };
            (project_id, uses, expiry, InviteRole::User(access))
        }
    };
    let expiry = match expiry.as_str() {
        "1d" => InviteExpiry::OneDay,
        "7d" => InviteExpiry::SevenDays,
        "never" => InviteExpiry::Never,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    let project = ProjectId::parse(&project).ok_or(StatusCode::BAD_REQUEST)?;
    manage(identity, move |admin| {
        let invite = admin
            .project_users()?
            .create_invite(&project, role, uses, expiry, SystemTime::now())
            .map_err(admin_error)?;
        Ok((
            StatusCode::CREATED,
            Json(json!({"id": invite.id().as_str(), "code": invite.code().as_str()})),
        ))
    })
    .await
}

async fn revoke_invite(
    Extension(identity): Extension<RequestIdentity>,
    Path(id): Path<String>,
) -> Api<StatusCode> {
    manage(identity, move |admin| {
        admin
            .project_users()?
            .revoke_invite(&id)
            .map_err(admin_error)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn list_access(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
) -> Api<Json<Value>> {
    with_access(&app, identity, |_, access| {
        let grants: Vec<_> = access
            .current_grants()?
            .into_iter()
            .map(|row| json!({"accountId": row.account.as_str(), "grant": row.grant}))
            .collect();
        Ok(Json(json!({"choices": access.choices, "grants": grants})))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceAccess {
    grant: GrantInput,
}

async fn replace_access(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    Path(id): Path<String>,
    Json(body): Json<ReplaceAccess>,
) -> Api<StatusCode> {
    let grant = body.grant.validate()?;
    with_access(&app, identity, move |admin, access| {
        access
            .named
            .replace(&admin.target(&id)?, grant)
            .map_err(access_error)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn item_users(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    Path(key): Path<ResourceKey>,
) -> Api<Json<Value>> {
    with_access(&app, identity, move |admin, access| {
        let item = access.item(&key)?;
        let accounts = admin
            .project_users()?
            .list_accounts()
            .map_err(admin_error)?;
        let names: BTreeMap<_, _> = accounts
            .iter()
            .filter(|row| row.capabilities.manage_access)
            .map(|row| (row.account.id().as_str(), row.account.username().as_str()))
            .collect();
        let mut users = Vec::new();
        for row in access.named.snapshot().map_err(access_error)? {
            let id = row.account.as_str();
            if item.owner_account_id.as_deref() == Some(id) {
                continue;
            }
            let Some(username) = names.get(id) else {
                continue;
            };
            let caller = Caller::Account(caller::Account {
                id: caller::AccountId::new(id).ok_or(UNAVAILABLE)?,
                role: caller::AccountRole::User,
            });
            users.push(json!({
                "id": id, "username": username,
                "granted": item.allowed(&caller, Some(&row.grant)),
                "everything": matches!(row.grant, Grant::Everything {} | Grant::AllProject {}),
            }));
        }
        Ok(Json(json!({"users": users})))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemGrant {
    granted: bool,
}

async fn set_item(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    Path((key, id)): Path<(ResourceKey, String)>,
    Json(body): Json<ItemGrant>,
) -> Api<StatusCode> {
    with_access(&app, identity, move |admin, access| {
        if access.item(&key)?.owner_account_id.as_deref() == Some(id.as_str()) {
            return Err(DENIED);
        }
        access
            .named
            .set_item(&admin.target(&id)?, &key, body.granted)
            .map_err(access_error)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}
