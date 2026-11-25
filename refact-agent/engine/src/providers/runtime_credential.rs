use crate::caps::BaseModelRecord;
use crate::chat::{stream_core::LlmStreamError, verify_provider_request};
use refact_providers::credential::{self, CheckedCredentialError};

pub(crate) type CredentialError = CheckedCredentialError<LlmStreamError>;

fn provider_id(model_rec: &BaseModelRecord) -> Result<&str, String> {
    model_rec
        .id
        .split_once('/')
        .map(|(provider_id, _)| provider_id)
        .filter(|provider_id| !provider_id.is_empty())
        .ok_or_else(|| "Command credential provider identity is unavailable".to_string())
}

pub async fn resolve(model_rec: &BaseModelRecord) -> Result<Option<String>, String> {
    let Some(spec) = model_rec.credential.as_ref() else {
        return Ok(None);
    };
    credential::resolve(provider_id(model_rec)?, spec, false)
        .await
        .map(Some)
}

pub(crate) async fn resolve_checked(
    model_rec: &BaseModelRecord,
) -> Result<Option<String>, CredentialError> {
    let Some(spec) = model_rec.credential.as_ref() else {
        return Ok(None);
    };
    credential::resolve_checked(
        provider_id(model_rec).map_err(CredentialError::Credential)?,
        spec,
        false,
        verify_provider_request,
    )
    .await
    .map(Some)
}

pub async fn refresh_after_rejection(
    model_rec: &BaseModelRecord,
    rejected_value: &str,
) -> Result<Option<String>, String> {
    let Some(spec) = model_rec.credential.as_ref() else {
        return Ok(None);
    };
    credential::refresh_after_rejection(provider_id(model_rec)?, spec, rejected_value)
        .await
        .map_err(|error| redact(error, Some(rejected_value)))
        .map(Some)
}

pub(crate) async fn refresh_after_rejection_checked(
    model_rec: &BaseModelRecord,
    rejected_value: &str,
) -> Result<Option<String>, CredentialError> {
    let Some(spec) = model_rec.credential.as_ref() else {
        return Ok(None);
    };
    credential::refresh_after_rejection_checked(
        provider_id(model_rec).map_err(CredentialError::Credential)?,
        spec,
        rejected_value,
        verify_provider_request,
    )
    .await
    .map_err(|error| match error {
        CredentialError::Credential(message) => {
            CredentialError::Credential(redact(message, Some(rejected_value)))
        }
        CredentialError::Admission(_) => error,
    })
    .map(Some)
}

pub fn redact(text: impl Into<String>, credential: Option<&str>) -> String {
    let text = text.into();
    match credential.filter(|value| !value.is_empty()) {
        Some(value) => text.replace(value, "[REDACTED]"),
        None => text,
    }
}
