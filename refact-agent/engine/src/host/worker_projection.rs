use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupervisionRef {
    pub mandate_id: String,
    pub owner_epoch: u64,
    pub chat_id: String,
    pub worker_agent_id: Option<String>,
}

/// Complete bounded snapshot, not an event or command delivery request.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerProjection {
    pub project_id: String,
    pub canonical_root: PathBuf,
    pub pid: u32,
    pub instance_token: String,
    pub cursor: u64,
    pub supervision: Vec<SupervisionRef>,
}
