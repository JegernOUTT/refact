//! Client-state publish helpers and project-path predicates (moved from `event_bus::metadata`).
//! The metadata topic producer itself stays in `crate::event_bus::metadata`.

use std::path::{Component, Path};

use refact_runtime_api::event_bus::{GapReason, Topic};

use super::{hub::Partition, project_key};
use crate::global_context::GlobalContext;

pub(crate) fn changed(gcx: &GlobalContext) {
    let mut generation = gcx
        .client_state_refresh
        .project_projection_generation
        .lock();
    *generation = generation.wrapping_add(1);
    gcx.client_state_refresh.project_projections.notify_one();
}

pub(crate) fn privacy_matches_changed(gcx: &GlobalContext) {
    gcx.client_state_refresh.privacy_matches_changed.notify_one();
}

pub(crate) fn config_filename(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "browser.yaml"
                    | "indexing.yaml"
                    | "web-search.yaml"
                    | "privacy.yaml"
                    | "trajectory.yaml"
                    | "trajectory-settings.yaml"
                    | "trajectories.yaml"
                    | "skills.yaml"
                    | "coordination.yaml"
                    | "project_information.yaml"
                    | "model_defaults.yaml"
                    | "defaults.yaml"
                    | "hooks.yaml"
            )
        })
}

pub(crate) fn project_path_changed(path: &Path) -> bool {
    if path.file_name().is_some_and(|name| name == "AGENTS.md") {
        return true;
    }
    let mut components = path.components();
    while let Some(component) = components.next() {
        if component == Component::Normal(".refact".as_ref())
            || component == Component::Normal(".claude".as_ref())
        {
            return config_filename(path)
                || components.next().is_some_and(|component| match component {
                    Component::Normal(name) => matches!(
                        name.to_str(),
                        Some(
                            "knowledge"
                                | "trajectories"
                                | "commands"
                                | "skills"
                                | "hooks"
                                | "modes"
                                | "subagents"
                                | "toolbox_commands"
                                | "code_lens"
                                | "integrations.d"
                                | "settings.json"
                                | "settings.local.json"
                        )
                    ),
                    _ => false,
                });
        }
    }
    false
}

const WORKSPACE_PROJECTIONS: &[Topic] = &[
    Topic::CatalogTools,
    Topic::CatalogCommands,
    Topic::CatalogHooks,
    Topic::CatalogCustomization,
    Topic::SettingsProjectDefaults,
    Topic::SettingsProjectConfigs,
    Topic::SettingsProjectInformation,
    Topic::SettingsIndexing,
    Topic::SettingsSkills,
    Topic::SettingsCoordination,
    Topic::SettingsPrivacyPolicy,
    Topic::SettingsPrivacyStatus,
    Topic::SetupStatus,
];

pub(crate) fn invalidate_workspace(gcx: &GlobalContext) {
    for &topic in WORKSPACE_PROJECTIONS {
        gcx.event_bus.invalidate(
            Partition::Project,
            project_key(gcx, topic),
            GapReason::EpochChanged,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_settings_and_setup_watches_exclude_unrelated_source_edits() {
        for path in [
            "root/AGENTS.md",
            "root/.refact/model_defaults.yaml",
            "root/.refact/knowledge/new.md",
            "root/.claude/commands/test.md",
            "root/.refact/trajectories",
        ] {
            assert!(project_path_changed(Path::new(path)), "{path}");
        }
        for path in [
            "root/src/file.rs",
            "root/settings.yaml",
            "root/.refact/git_noise",
        ] {
            assert!(!project_path_changed(Path::new(path)), "{path}");
        }
    }
}
