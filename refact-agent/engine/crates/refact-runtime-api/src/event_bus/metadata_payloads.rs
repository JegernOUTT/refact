use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderReadinessState {
    Active,
    Configured,
    NotConfigured,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReadinessItem {
    pub name: String,
    pub base_provider: String,
    pub enabled: bool,
    pub has_credentials: bool,
    pub status: ProviderReadinessState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOAuthItem {
    pub name: String,
    pub base_provider: String,
    pub configured: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderItems<T> {
    pub providers: Vec<T>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaUnavailableReason {
    NotObserved,
    Unsupported,
    RefreshFailed,
    Unavailable,
}
