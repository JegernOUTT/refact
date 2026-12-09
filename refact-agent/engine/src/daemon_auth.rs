//! Bearer-token authorization for requests the daemon forwards to this worker (moved from
//! `http::routers::v1::work`).

use axum::http::HeaderMap;

use crate::app_state::AppState;
use crate::coordination::error::WorkError;

pub(crate) fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), WorkError> {
    let Some(expected) = app.gcx.cmdline.daemon_auth_token.as_deref() else {
        return Ok(());
    };
    let denied = || WorkError::new("unauthorized", "daemon authorization required", false);
    let token = crate::host::auth_tokens::bearer_token_from_headers(headers).ok_or_else(denied)?;
    if !expected.is_empty() && crate::host::auth_tokens::token_matches(token, expected) {
        return Ok(());
    }
    Err(denied())
}
