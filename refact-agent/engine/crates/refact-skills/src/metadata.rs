//! Serialized skill metadata and validation of the legacy `SKILL.md` header.

use std::path::{Path, PathBuf};

use refact_ext_common::frontmatter::parse_frontmatter_and_body;
use refact_ext_common::yaml_util::{yaml_bool, yaml_str, yaml_str_list};
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use crate::provenance::CommandSource;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillIndex {
    pub name: String,
    pub description: String,
    pub user_invocable: bool,
    pub source: CommandSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillFull {
    pub index: SkillIndex,
    pub argument_hint: String,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub context: Option<String>,
    pub agent: Option<String>,
    pub body: String,
    pub skill_dir: PathBuf,
}

pub(crate) fn parse_skill_full(
    content: &str,
    skill_dir: &Path,
    skill_md: &Path,
    source: CommandSource,
) -> Option<SkillFull> {
    let (fm, body) = parse_frontmatter_and_body(content);
    let index = validate_index(&fm, skill_dir, skill_md, source, true)?;
    let argument_hint = yaml_str(&fm, "argument-hint");
    let allowed_tools = yaml_str_list(&fm, "allowed-tools");
    let model = fm
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let context = fm
        .get("context")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let agent = fm
        .get("agent")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    Some(SkillFull {
        index,
        argument_hint,
        allowed_tools,
        model,
        context,
        agent,
        body,
        skill_dir: skill_dir.to_path_buf(),
    })
}

pub(crate) fn parse_skill_index(
    header: &str,
    skill_dir: &Path,
    skill_md: &Path,
    source: CommandSource,
) -> Option<SkillIndex> {
    let (fm, _) = parse_frontmatter_and_body(header);
    validate_index(&fm, skill_dir, skill_md, source, false)
}

fn validate_index(
    fm: &Value,
    skill_dir: &Path,
    skill_md: &Path,
    source: CommandSource,
    warn_on_missing: bool,
) -> Option<SkillIndex> {
    let name = yaml_str(fm, "name");
    if name.is_empty() {
        if warn_on_missing {
            tracing::warn!("SKILL.md missing required 'name' field: {:?}", skill_md);
        }
        return None;
    }
    let dir_name = skill_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name != dir_name {
        tracing::warn!(
            "SKILL.md name '{}' doesn't match directory name '{}', skipping: {:?}",
            name,
            dir_name,
            skill_md
        );
        return None;
    }
    let description = yaml_str(fm, "description");
    if description.is_empty() {
        if warn_on_missing {
            tracing::warn!(
                "SKILL.md missing required 'description' field: {:?}",
                skill_md
            );
        }
        return None;
    }
    Some(SkillIndex {
        name,
        description,
        user_invocable: yaml_bool(fm, "user-invocable", true),
        source,
    })
}
