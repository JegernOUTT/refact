//! Organization types core needs without the organization service (moved from
//! `organization::types`).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaxonomyKind {
    Topics,
    Tags,
}
impl TaxonomyKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Topics => "topics",
            Self::Tags => "tags",
        }
    }
}
