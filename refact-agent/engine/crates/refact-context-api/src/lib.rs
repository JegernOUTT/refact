use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub trait ShutdownAccess: Send + Sync {
    fn shutdown_flag(&self) -> Arc<AtomicBool>;
}

pub trait PathsAccess: Send + Sync {
    fn cache_dir(&self) -> PathBuf;
    fn config_dir(&self) -> PathBuf;
    fn workspace_folders(&self) -> Vec<PathBuf>;
}

#[cfg(feature = "http-client")]
pub trait HttpClientAccess: Send + Sync {
    fn http_client(&self) -> reqwest::Client;
}
