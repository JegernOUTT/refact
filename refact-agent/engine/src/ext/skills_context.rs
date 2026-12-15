use std::path::Path;
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::ext::config_dirs::read_skills_config;
use crate::ext::skills::load_skill_linked_file;

pub const SKILLS_CONTEXT_MARKER: &str = "skills_context";

#[derive(Debug, Default, Clone)]
pub struct SkillsTrackingInfo {
    pub available_count: usize,
    pub included_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillsAutoTrigger {
    InjectFull,
    #[default]
    IndexOnly,
    Off,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SkillsConfig {
    #[serde(default)]
    pub auto_trigger: SkillsAutoTrigger,
    #[serde(default)]
    pub preload: Vec<String>,
    #[serde(default)]
    pub workflows: std::collections::BTreeMap<String, Vec<String>>,
}

pub async fn load_skills_config(app: &AppState, projects: &[std::path::PathBuf]) -> SkillsConfig {
    for dir in projects.iter().rev() {
        if let Some(config) = read_skills_config(dir, ".refact/skills.yaml").await {
            return config;
        }
    }
    read_skills_config(&app.paths.config_dir, "skills.yaml")
        .await
        .unwrap_or_default()
}

const MAX_INCLUDES: usize = 5;

#[derive(Clone, Copy)]
pub(crate) enum SkillCompanions<'a> {
    Directory(&'a Path),
    Embedded(&'a str),
}

pub(crate) async fn expand_skill_includes(
    body: &str,
    source: SkillCompanions<'_>,
) -> Result<(String, Vec<std::path::PathBuf>), String> {
    let mut lines = Vec::new();
    let mut provenance = Vec::new();
    let mut include_count = 0;
    let mut included_bytes = 0;
    for line in body.lines() {
        let Some(path) = line.trim().strip_prefix("@include ").map(str::trim) else {
            lines.push(line.to_owned());
            continue;
        };
        include_count += 1;
        if include_count > MAX_INCLUDES {
            return Err(format!(
                "Skill companion include limit exceeded ({MAX_INCLUDES})"
            ));
        }
        let content = match source {
            SkillCompanions::Directory(dir) => load_skill_linked_file(dir, path).await,
            SkillCompanions::Embedded(id) => {
                super::skills::builtin::load_reference(id, path).map(str::to_owned)
            }
        }
        .ok_or_else(|| {
            format!("Skill companion '{path}' is unreadable, oversized, or outside the pack")
        })?;
        included_bytes += content.len();
        if included_bytes > 48 * 1024 {
            return Err("Combined skill companion context exceeds 48 KiB".into());
        }
        if let SkillCompanions::Directory(dir) = source {
            provenance.push(dir.join(path));
        }
        lines.push(content);
    }
    Ok((lines.join("\n"), provenance))
}

pub(crate) fn model_index_text(
    indices: &[crate::ext::skills::SkillIndex],
) -> (String, Vec<String>) {
    let mut offered = Vec::new();
    let mut text =
        "## Available skills\nBefore specialized work, choose the closest guide and call native `activate_skill` with its exact name. These are headers, not loaded instructions. Skip guides already supplied; add others only as the task changes.\n"
            .to_string();
    for skill in indices
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .take(64)
    {
        let description: String = skill.description.chars().take(320).collect();
        if text.len() + description.len() + skill.name.len() + 7 > 12 * 1024 {
            break;
        }
        text.push_str(&format!("- **{}**: {}\n", skill.name, description));
        offered.push(skill.name.clone());
    }
    (text, offered)
}
