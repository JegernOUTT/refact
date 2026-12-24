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

pub(crate) const MAX_INDEXED: usize = 64;
pub(crate) const MAX_INDEXED_LENT: usize = 32;
const LENT_HEADING: &str = "\n## Skills lent by the user's editor\n";

pub(crate) fn model_index_text(
    indices: &[&crate::ext::skills::SkillIndex],
) -> (String, Vec<String>) {
    let mut text =
        "## Available skills\nHeaders only. For a relevant inactive skill and a free slot, call native `activate_skill` by exact name now. If no domain skill fits, use `await skill_search(query=...)` when available before inventing a workflow. Inspect candidates; use `skill_enable` for one-off work or `skill_install` for reusable project skills when writes are in scope.\n"
            .to_string();
    let offered = push_headers(&mut text, indices, MAX_INDEXED, 12 * 1024);
    (text, offered)
}

/// Appends the skills an editor lends. They have their own space, so that they take none from the
/// others.
pub(crate) fn push_lent_index(
    text: &mut String,
    indices: &[&crate::ext::skills::SkillIndex],
) -> Vec<String> {
    text.push_str(LENT_HEADING);
    text.push_str("For this chat only. Only these skills tell which commands the editor's MCP tools take, so load the matching one with the native tool `activate_skill` before you call such a tool.\n");
    let max_bytes = text.len() + 8 * 1024;
    push_headers(text, indices, MAX_INDEXED_LENT, max_bytes)
}

/// How long the list may become with the skills of MCP servers, which follow the lent ones.
pub(crate) fn max_index_bytes(index: &str) -> usize {
    let lent = index.find(LENT_HEADING).map_or(0, |at| index.len() - at);
    16 * 1024 + lent
}

fn push_headers(
    text: &mut String,
    indices: &[&crate::ext::skills::SkillIndex],
    max_count: usize,
    max_bytes: usize,
) -> Vec<String> {
    let mut offered = Vec::new();
    for skill in indices
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .take(max_count)
    {
        let hint = skill.when_to_use.as_deref().unwrap_or_default().trim();
        let mut description: String = skill.description.chars().take(320).collect();
        if !hint.is_empty() {
            description = format!(
                "{} · When: {}",
                description.chars().take(184).collect::<String>(),
                hint.chars().take(128).collect::<String>()
            );
        }
        let line = format!(
            "- **{}**: {}\n",
            skill.name,
            description.replace(['\r', '\n'], " ")
        );
        if text.len() + line.len() > max_bytes {
            break;
        }
        text.push_str(&line);
        offered.push(skill.name.clone());
    }
    offered
}
