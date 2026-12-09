//! Typed, project-scoped resource adapter contracts.
//!
//! Adapters receive reviewed action specs and opaque, typed draft/material references. They never
//! accept a caller-selected filesystem path or command string.

use refact_buddy_core::operator_types::ActionSpec;

// moved to refact_buddy_core::resources
#[doc(hidden)]
pub use refact_buddy_core::resources::{
    DraftRegistry, RecoveryDescriptor, RecoveryMaterialStore, ResourceApplyReceipt,
    ResourceApplyState, ResourceCapabilities, ResourceError, ResourcePreview,
};

pub mod customization;
pub mod default_models;
pub mod extensions;
pub mod history;
pub mod hooks;
pub mod integrations;
pub mod memory;
pub mod project_code;
pub mod providers;
pub mod retention;
pub mod settings;
pub mod worktree_housekeeping;

/// Authorization and explicit-grant processing belong to B08, outside this interface.
pub trait ResourceAdapter: Send + Sync {
    fn adapter_id(&self) -> &str;
    fn capabilities(&self) -> ResourceCapabilities;
    fn preview(&self, spec: &ActionSpec) -> Result<ResourcePreview, ResourceError>;
    fn apply(&self, spec: &ActionSpec) -> Result<ResourceApplyReceipt, ResourceError>;
    fn verify(&self, spec: &ActionSpec, expected_post_version: &str)
        -> Result<bool, ResourceError>;
    fn recover(
        &self,
        spec: &ActionSpec,
        recovery: &RecoveryDescriptor,
    ) -> Result<ResourceApplyState, ResourceError>;
}

#[async_trait::async_trait]
pub trait AsyncResourceAdapter: Send + Sync {
    /// Version produced by recovery; monotonic owners must not restore an old epoch.
    async fn recovered_version(
        &self,
        spec: &ActionSpec,
        _recovery: &RecoveryDescriptor,
    ) -> Result<String, ResourceError> {
        Ok(spec.expected_version.clone())
    }

    fn adapter_id(&self) -> &str;
    fn capabilities(&self) -> ResourceCapabilities;
    async fn preview(&self, spec: &ActionSpec) -> Result<ResourcePreview, ResourceError>;
    async fn apply(&self, spec: &ActionSpec) -> Result<ResourceApplyReceipt, ResourceError>;
    async fn verify(
        &self,
        spec: &ActionSpec,
        expected_post_version: &str,
    ) -> Result<bool, ResourceError>;
    async fn recover(
        &self,
        spec: &ActionSpec,
        recovery: &RecoveryDescriptor,
    ) -> Result<ResourceApplyState, ResourceError>;
}
