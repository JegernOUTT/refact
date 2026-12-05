//! Skill data, local discovery and loading, and transport-agnostic public catalog discovery.
//!
//! The engine owns live state, policy and approvals, network and credentials,
//! and tool execution. This library does not execute skill content or issue grants.

pub mod catalog;
pub mod catalog_service;
pub mod discovery;
pub mod identity;
pub mod matching;
pub mod metadata;
pub mod preflight;
pub mod provenance;
pub mod rendering;
pub mod source;
pub mod staging;
pub mod tool_manifest;

pub use discovery::{load_skill_full, load_skill_indices};
pub use identity::validate_skill_id;
pub use matching::{select_relevant_skills, skill_relevance_score};
pub use metadata::{SkillFull, SkillIndex};
pub use provenance::CommandSource;
pub use rendering::load_skill_linked_file;
pub use source::ExtDirs;
