//! Skill data, local discovery, public catalogs, and backend-independent install planning.
//!
//! The engine owns live state, policy and approvals, network and credentials,
//! and tool execution. This library does not execute skill content or issue grants.

pub mod builtin;
pub mod catalog;
pub mod catalog_service;
pub mod discovery;
mod file_io;
pub mod fixture_eval;
pub mod identity;
pub mod install_plan;
pub mod matching;
pub mod metadata;
pub mod pack_source;
pub mod preflight;
pub mod provenance;
pub mod rendering;
pub mod search;
pub mod source;
pub mod staged_review;
pub mod staging;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tool_manifest;

pub use discovery::{
    load_skill_full, load_skill_indices, resolve_skill, resolve_skill_candidates,
    resolve_skill_name, resolve_skills, validate_available_skill_id, ResolvedSkill, SkillCandidate,
    SkillCandidateStatus, SkillError, SkillErrorCode, SkillResolution, SkillRootDiagnostic,
    MAX_SKILL_BYTES,
};
pub use identity::{validate_skill_id, validate_skill_invocation_id, EDITOR_NAMESPACE};
pub use matching::{select_relevant_skills, skill_relevance_score};
pub use metadata::{SkillFull, SkillIndex};
pub use provenance::CommandSource;
pub use rendering::{load_skill_linked_file, read_linked_file};
pub use source::{ExtDirs, SkillRoot, SkillRoots};
