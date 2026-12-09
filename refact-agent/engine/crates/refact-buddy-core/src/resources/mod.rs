//! Typed, project-scoped resource contracts shared by Buddy's resource adapters and the engine
//! owners they call: apply states, receipts, recovery descriptors, draft/material registries and
//! the resource error (moved from the engine's `buddy::resources`; the adapter traits stay there).

pub mod customization;
pub mod hooks;
pub mod integrations;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceCapabilities {
    pub preview: bool,
    pub apply: bool,
    pub verify: bool,
    pub recover: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ResourceApplyState {
    /// Disk bytes are durable; the owner must explicitly reload its registry.
    DiskDoneReloadNeeded,
    Applied,
    NotApplied,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourcePreview {
    pub resource_id: String,
    pub expected_version: String,
    pub proposed_version: String,
    pub reload_needed: bool,
    pub diff: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResourceApplyReceipt {
    pub resource_id: String,
    /// Opaque reference only; no potentially sensitive preimage bytes are exposed.
    pub previous_material_reference: String,
    pub expected_post_version: String,
    pub state: ResourceApplyState,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecoveryDescriptor {
    pub previous_material_reference: String,
    pub expected_post_version: String,
}

/// A `parameter_ref` is an opaque lookup key for a typed, previously validated draft.
pub trait DraftRegistry<D>: Send + Sync {
    fn get(&self, parameter_ref: &str) -> Result<D, ResourceError>;
}

/// Stores sensitive recovery preimages outside public action receipts.
pub trait RecoveryMaterialStore: Send + Sync {
    fn put(&self, bytes: &[u8]) -> Result<String, ResourceError>;
    fn get(&self, reference: &str) -> Result<Vec<u8>, ResourceError>;
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ResourceError {
    UnsupportedResource,
    InvalidResourceId,
    ProjectScopeMismatch,
    PathEscapesProject,
    SymlinkNotAllowed,
    ParameterReferenceMissing,
    DraftDoesNotMatchResource,
    VersionMismatch,
    ValidationFailed(String),
    KnownPartial {
        receipt: ResourceApplyReceipt,
        reason: String,
    },
    NotApplied(String),
    MaterialUnavailable,
    ResourceMissing,
    Io(String),
}

impl From<std::io::Error> for ResourceError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}
