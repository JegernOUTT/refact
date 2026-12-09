//! The privacy status projection shared by the settings topic and the privacy routes (moved from
//! `http::routers::v1::privacy`).

use serde::Serialize;

use crate::app_state::AppState;

#[derive(Debug, Serialize)]
pub struct PrivacyStatusResponse {
    pub platform: String,
    pub config_error: Option<String>,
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
