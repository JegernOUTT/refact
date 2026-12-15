use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use refact_auth_core::{
    AccountRole, AccountStoreError, AdministrationError, Invite, InviteError, NewSession,
    PasswordError, ProjectId, ResetLink, ResetLinkError, SignInError, UsernameError,
};
use refact_lsp::event_bus_core::grant_store::GrantStore;
use refact_lsp::event_bus_core::project_access::{ProjectAccess, ProjectAccessError};
use refact_lsp::host::auth_tokens::browser_form::{
    read_reset_form, read_resume_form, read_sign_in_form, SignInForm, SignInFormError,
};
use refact_lsp::host::browser_session_cookie::{
    browser_session_from_headers, clear_browser_session_cookie, issue_browser_session_cookie,
    BrowserSessionCookie, SessionCookieTransport,
};
use refact_lsp::http::multiuser::RequestIdentity;
use refact_runtime_api::caller::{Caller, MultiUserMode};
use refact_runtime_api::whoami::WhoamiResponse;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[cfg(test)]
mod tests;

pub fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/auth/disable", post(disable))
        .route("/auth/invite/:code", get(invite_status).post(accept_invite))
        .route("/auth/reset/:code", get(reset_status).post(reset_password))
        .route_layer(middleware::from_fn(require_enabled))
        .route("/auth/whoami", get(whoami))
        .route("/auth/enable", post(enable))
        .route_layer(middleware::map_response(private_response))
}

async fn require_enabled(request: Request<Body>, next: middleware::Next<Body>) -> Response {
    match request.extensions().get::<RequestIdentity>() {
        Some(identity) if identity.mode == MultiUserMode::Off => {
            StatusCode::NOT_FOUND.into_response()
        }
        Some(_) => next.run(request).await,
        None => UNAVAILABLE.into_response(),
    }
}

async fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    response
}

type Failure = (StatusCode, &'static str);
type Reply<T = Response> = Result<T, Failure>;
const UNAVAILABLE: Failure = (
    StatusCode::SERVICE_UNAVAILABLE,
    "Account service unavailable. Try again later.",
);
const FORBIDDEN: Failure = (StatusCode::FORBIDDEN, "This action is not allowed.");
const EMPTY_PASSWORD: Failure = (StatusCode::BAD_REQUEST, "Enter a password.");
const EXPIRED: Failure = (StatusCode::GONE, "This link is no longer available.");
const TRANSPORT: SessionCookieTransport = SessionCookieTransport::Http;

fn username_error(error: UsernameError) -> Failure {
    let message = match error {
        UsernameError::InvalidLength => "Username must be 2 to 32 characters long.",
        UsernameError::InvalidFirstCharacter => "Start your username with A–Z, a–z or 0–9.",
        UsernameError::InvalidCharacter => "Use only A–Z, a–z, 0–9, dots, dashes or underscores.",
        UsernameError::Reserved => "This username is reserved. Choose a different one.",
        UsernameError::LooksLikeChatAlias => {
            "This looks like a chat alias. Try replacing the dash with _."
        }
    };
    (StatusCode::BAD_REQUEST, message)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionInfo<'a> {
    #[serde(flatten)]
    session: WhoamiResponse,
    project_id: Option<&'a str>,
    workspace_sync_allowed: bool,
    setup_allowed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_allowed: Option<bool>,
}

async fn whoami(
    Extension(identity): Extension<RequestIdentity>,
    app: Option<Extension<crate::app_state::AppState>>,
) -> Reply {
    let workspace_sync_allowed = match &identity.caller {
        _ if identity.check_workspace_identity().is_err() => false,
        Caller::Account(account)
            if account.role == refact_runtime_api::caller::AccountRole::User =>
        {
            let Extension(app) = app.ok_or(UNAVAILABLE)?;
            let root = identity.root.as_deref().ok_or(UNAVAILABLE)?;
            match refact_lsp::http::resource_guard::member(&app, &identity.caller, root).await {
                Ok(()) => true,
                Err(StatusCode::FORBIDDEN) => false,
                Err(_) => return Err(UNAVAILABLE),
            }
        }
        _ => true,
    };
    Ok(Json(SessionInfo {
        session: identity.whoami().map_err(|_| UNAVAILABLE)?,
        project_id: identity.project.as_ref().map(ProjectId::as_str),
        workspace_sync_allowed,
        setup_allowed: identity.setup_allowed,
        resume_allowed: identity.resume_allowed.then_some(true),
    })
    .into_response())
}

async fn blocking(action: impl FnOnce() -> Reply + Send + 'static) -> Reply {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|_| UNAVAILABLE)?
}

fn mount(identity: &RequestIdentity) -> Reply<&str> {
    if identity.mount == "/"
        || identity
            .project
            .as_ref()
            .is_some_and(|project| identity.mount == format!("/p/{}/", project.as_str()))
    {
        Ok(&identity.mount)
    } else {
        Err(UNAVAILABLE)
    }
}

fn signed_in(mount: &str, session: &NewSession) -> Reply {
    let cookie = issue_browser_session_cookie(session.token().as_str(), TRANSPORT)
        .map_err(|_| UNAVAILABLE)?;
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to(mount)).into_response())
}

fn form_error(error: SignInFormError) -> Failure {
    match error {
        SignInFormError::UnsupportedContentType => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected a browser form.",
        ),
        SignInFormError::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "This form is too large."),
        _ => (StatusCode::BAD_REQUEST, "Invalid form submission."),
    }
}

async fn credentials(request: Request<Body>) -> Reply<SignInForm> {
    let (parts, body) = request.into_parts();
    read_sign_in_form(&parts.headers, body)
        .await
        .map_err(form_error)
}

async fn login(Extension(identity): Extension<RequestIdentity>, request: Request<Body>) -> Reply {
    let form = credentials(request).await?;
    blocking(move || {
        let mount = mount(&identity)?;
        match identity.accounts.sign_in(form.username(), form.password()) {
            Ok(session) => signed_in(mount, &session),
            Err(SignInError::Denied) => {
                Ok(Redirect::to(&format!("{mount}#/sign-in?error=invalid")).into_response())
            }
            Err(_) => Err(UNAVAILABLE),
        }
    })
    .await
}

async fn logout(Extension(identity): Extension<RequestIdentity>, headers: HeaderMap) -> Reply {
    let session = browser_session_from_headers(&headers);
    blocking(move || {
        let mount = mount(&identity)?;
        if let BrowserSessionCookie::Valid(token) = session {
            identity
                .accounts
                .sign_out(token.as_str())
                .map_err(|_| UNAVAILABLE)?;
        }
        Ok((
            [(header::SET_COOKIE, clear_browser_session_cookie(TRANSPORT))],
            Redirect::to(&format!("{mount}#/sign-in")),
        )
            .into_response())
    })
    .await
}

async fn enable(Extension(identity): Extension<RequestIdentity>, request: Request<Body>) -> Reply {
    if identity.mode != MultiUserMode::Off || identity.caller != Caller::Owner {
        return Err(FORBIDDEN);
    }
    if identity.resume_allowed {
        let (parts, body) = request.into_parts();
        if !read_resume_form(&parts.headers, body)
            .await
            .map_err(form_error)?
        {
            return Err(FORBIDDEN);
        }
        return blocking(move || {
            let mount = mount(&identity)?;
            identity
                .accounts
                .set_mode(
                    refact_auth_core::AdministrationActor::VerifiedHostOwner,
                    refact_auth_core::MultiUserMode::On,
                )
                .map_err(|_| UNAVAILABLE)?;
            Ok(Redirect::to(mount).into_response())
        })
        .await;
    }
    if !identity.setup_allowed {
        return Err(FORBIDDEN);
    }
    let form = credentials(request).await?;
    blocking(move || {
        let mount = mount(&identity)?;
        identity
            .accounts
            .ensure_directory()
            .map_err(|_| UNAVAILABLE)?;
        match identity
            .accounts
            .bootstrap_first_admin_session(form.username(), form.password())
        {
            Ok(session) => signed_in(mount, &session),
            Err(SignInError::Store(AccountStoreError::Username(error))) => {
                Err(username_error(error))
            }
            Err(SignInError::Store(AccountStoreError::Password(PasswordError::TooShort))) => {
                Err(EMPTY_PASSWORD)
            }
            Err(SignInError::Store(AccountStoreError::AlreadyInitialized)) => {
                Err((StatusCode::CONFLICT, "Accounts have already been set up."))
            }
            Err(_) => Err(UNAVAILABLE),
        }
    })
    .await
}

async fn disable(Extension(identity): Extension<RequestIdentity>) -> Reply {
    if !identity.disable_allowed
        || identity.mode != MultiUserMode::On
        || identity.actor().is_none()
        || !identity.revalidate().await
    {
        return Err(FORBIDDEN);
    }
    blocking(move || {
        let actor = identity.actor().ok_or(FORBIDDEN)?;
        match identity
            .accounts
            .set_mode(actor, refact_auth_core::MultiUserMode::Off)
        {
            Ok(()) => Ok(StatusCode::NO_CONTENT.into_response()),
            Err(AdministrationError::Disabled | AdministrationError::Denied) => Err(FORBIDDEN),
            Err(_) => Err(UNAVAILABLE),
        }
    })
    .await
}

#[derive(Deserialize)]
struct Link {
    code: String,
}

fn unavailable_link() -> Response {
    Json(json!({ "status": "unavailable" })).into_response()
}

async fn invite_status(
    Extension(identity): Extension<RequestIdentity>,
    Path(link): Path<Link>,
) -> Reply {
    blocking(move || {
        let Some(project) = identity.project.as_ref() else {
            return Ok(unavailable_link());
        };
        let now = SystemTime::now();
        let invite = identity
            .accounts
            .inspect_invite(&link.code, project, now)
            .map_err(|_| UNAVAILABLE)?;
        let Invite::Usable(invite) = invite else {
            return Ok(unavailable_link());
        };
        let role = match invite.role() {
            AccountRole::Admin => "admin",
            AccountRole::User => "user",
        };
        let mut status = json!({"status": "ready", "role": role, "usesLeft": invite.uses_left()});
        if let Some(expiry) = invite.expires_at() {
            let elapsed = now.duration_since(UNIX_EPOCH).map_err(|_| UNAVAILABLE)?;
            status["expiresInSeconds"] = json!(expiry.saturating_sub(elapsed).as_secs());
        }
        Ok(Json(status).into_response())
    })
    .await
}

async fn accept_invite(
    Extension(identity): Extension<RequestIdentity>,
    Path(link): Path<Link>,
    request: Request<Body>,
) -> Reply {
    let form = credentials(request).await?;
    blocking(move || {
        let mount = mount(&identity)?;
        let project = identity.project.as_ref().ok_or(EXPIRED)?;
        let root = identity.root.as_deref().ok_or(UNAVAILABLE)?;
        let grants = GrantStore::new(root).map_err(|_| UNAVAILABLE)?;
        let access = ProjectAccess::new(&identity.accounts, project, &grants);
        match access.accept_invite(
            &link.code,
            form.username(),
            form.password(),
            SystemTime::now(),
        ) {
            Ok(accepted) => signed_in(mount, accepted.session()),
            Err(ProjectAccessError::Invite(InviteError::Unavailable | InviteError::Disabled)) => {
                Err(EXPIRED)
            }
            Err(ProjectAccessError::Invite(InviteError::Username(error))) => {
                Err(username_error(error))
            }
            Err(ProjectAccessError::Invite(InviteError::Password(PasswordError::TooShort))) => {
                Err(EMPTY_PASSWORD)
            }
            Err(ProjectAccessError::Invite(InviteError::UsernameTaken)) => Err((
                StatusCode::CONFLICT,
                "That username is unavailable. Choose another.",
            )),
            Err(_) => Err(UNAVAILABLE),
        }
    })
    .await
}

async fn reset_status(
    Extension(identity): Extension<RequestIdentity>,
    Path(link): Path<Link>,
) -> Reply {
    blocking(move || {
        let link = identity
            .accounts
            .inspect_reset_link(&link.code, SystemTime::now())
            .map_err(|_| UNAVAILABLE)?;
        Ok(match link {
            ResetLink::Usable(account) => {
                Json(json!({"status": "ready", "account": account.as_str()})).into_response()
            }
            ResetLink::Unavailable => unavailable_link(),
        })
    })
    .await
}

async fn reset_password(
    Extension(identity): Extension<RequestIdentity>,
    Path(link): Path<Link>,
    request: Request<Body>,
) -> Reply {
    let (parts, body) = request.into_parts();
    let form = read_reset_form(&parts.headers, body)
        .await
        .map_err(form_error)?;
    blocking(move || {
        let mount = mount(&identity)?;
        match identity
            .accounts
            .reset_password(&link.code, form.password(), SystemTime::now())
        {
            Ok(_) => Ok(Redirect::to(&format!("{mount}#/sign-in")).into_response()),
            Err(ResetLinkError::Unavailable | ResetLinkError::Disabled) => Err(EXPIRED),
            Err(ResetLinkError::Password(PasswordError::TooShort)) => Err(EMPTY_PASSWORD),
            Err(_) => Err(UNAVAILABLE),
        }
    })
    .await
}
