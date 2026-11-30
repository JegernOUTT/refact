use std::path::{Component, Path};
use std::sync::Arc;

use refact_core::provider_types::{project_model_defaults_path, ProjectModelDefaults, ProviderDefaults};
use refact_runtime_api::event_bus::{GapReason, Topic};
use serde::Serialize;

use super::{hub::Partition, project_key};
use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::{
    at_commands, at_tools, browser_settings, customization, privacy, project_configs,
    settings_config, setup_status,
};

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

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    let client_state = gcx.client_state.clone();
    let hub = gcx.event_bus.clone();
    let keys = [
        Topic::CatalogCaps,
        Topic::CatalogModes,
        Topic::WorkspaceIndexing,
    ]
    .map(|topic| project_key(gcx, topic));
    gcx.event_bus.keep_producer(tokio::spawn(async move {
        client_state.project_onto_event_bus(&hub, keys).await;
    }));
    crate::file_index::start_status_projection(gcx);
    let weak = Arc::downgrade(gcx);
    let refresh = gcx.client_state_refresh.clone();
    let closed = gcx.client_state.cancellation();
    let mut workspace = gcx
        .workspace_changed_tx
        .as_ref()
        .map(|sender| sender.subscribe());
    let mut shutdown = gcx.event_bus.shutdown_receiver();
    gcx.event_bus.keep_producer(tokio::spawn(async move {
        let mut privacy_only = false;
        loop {
            if *shutdown.borrow() {
                return;
            }
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            if gcx.shutdown_flag.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let generation = *refresh.project_projection_generation.lock();
            let workspace_generation = gcx.client_state.workspace_generation();
            tokio::select! {
                _ = closed.cancelled() => return,
                _ = shutdown.changed() => return,
                _ = async {
                    if privacy_only {
                        let app = AppState::from_gcx(gcx.clone()).await;
                        let policy = privacy::privacy_policy_projection(&app, false).await;
                        replace(&gcx, generation, workspace_generation, Topic::SettingsPrivacyPolicy, policy.as_ref());
                        let status = privacy::privacy_status_projection(&app);
                        replace(&gcx, generation, workspace_generation, Topic::SettingsPrivacyStatus, Some(&status));
                    } else {
                        refresh_metadata(&gcx, generation, workspace_generation).await;
                    }
                } => {},
            }
            drop(gcx);
            privacy_only = tokio::select! {
                biased;
                _ = closed.cancelled() => return,
                _ = shutdown.changed() => return,
                _ = refresh.project_projections.notified() => false,
                _ = async {
                    if let Some(receiver) = workspace.as_mut() {
                        if matches!(receiver.recv().await, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                            std::future::pending::<()>().await;
                        }
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => false,
                _ = refresh.privacy_matches_changed.notified() => true,
            };
        }
    }));
}

fn replace(
    gcx: &GlobalContext,
    generation: u64,
    workspace: u64,
    topic: Topic,
    payload: Option<&impl Serialize>,
) {
    let _roots = gcx.documents_state.workspace_folders.lock().unwrap();
    let current = gcx
        .client_state_refresh
        .project_projection_generation
        .lock();
    if generation != *current || workspace != gcx.client_state.workspace_generation() {
        return;
    }
    let key = project_key(gcx, topic);
    if payload.is_some_and(|value| {
        gcx.event_bus
            .replace(Partition::Project, key.clone(), value)
            .is_ok()
    }) {
        return;
    }
    gcx.event_bus
        .invalidate(Partition::Project, key, GapReason::SourceLag);
}

#[derive(Serialize)]
struct ScopedSettings<T> {
    global: Option<T>,
    project: Option<T>,
}

#[derive(Serialize)]
struct ProjectDefaultsProjection {
    project_available: bool,
    project_root: Option<String>,
    path: Option<String>,
    defaults: ProjectModelDefaults,
}

async fn project_defaults(root: Option<&Path>) -> Result<ProjectDefaultsProjection, String> {
    match root {
        Some(root) => Ok(ProjectDefaultsProjection {
            project_available: true,
            project_root: Some(root.to_string_lossy().into_owned()),
            path: Some(
                project_model_defaults_path(root)
                    .to_string_lossy()
                    .into_owned(),
            ),
            defaults: ProjectModelDefaults::load(root).await?,
        }),
        None => Ok(ProjectDefaultsProjection {
            project_available: false,
            project_root: None,
            path: None,
            defaults: ProjectModelDefaults::default(),
        }),
    }
}

async fn refresh_metadata(gcx: &Arc<GlobalContext>, generation: u64, workspace: u64) {
    let app = AppState::from_gcx(gcx.clone()).await;
    let roots = crate::files_correction::get_project_dirs(gcx.clone()).await;
    let root = roots.first().map(|path| path.as_path());
    macro_rules! publish {
        ($topic:ident, $value:expr) => {
            replace(gcx, generation, workspace, Topic::$topic, Some(&$value));
        };
        ($topic:ident, ? $value:expr) => {
            replace(gcx, generation, workspace, Topic::$topic, $value.ok().as_ref());
        };
    }
    publish!(SetupStatus, setup_status::setup_status(gcx.clone()).await);
    let (
        registry,
        defaults,
        defaults_project,
        indexing_global,
        indexing_project,
        coordination_global,
        coordination_project,
        trajectory,
        browser,
        search,
    ) = tokio::join!(
        crate::yaml_configs::customization_registry::get_project_registry(gcx.clone()),
        tokio::fs::read_to_string(gcx.config_dir.join("providers.d/defaults.yaml")),
        project_defaults(root),
        settings_config::indexing_settings_projection(&app, "global"),
        settings_config::indexing_settings_projection(&app, "project"),
        settings_config::coordination_response(&app, "global"),
        settings_config::coordination_response(&app, "project"),
        settings_config::trajectory_projection(&app),
        browser_settings::load_projection(&gcx.config_dir),
        crate::web_search_settings::load_web_search_settings(gcx.clone()),
    );
    let defaults = match defaults {
        Ok(raw) => ProviderDefaults::from_yaml_read_only(Some(&raw)).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Some(ProviderDefaults::default())
        }
        Err(_) => None,
    };
    replace(
        gcx,
        generation,
        workspace,
        Topic::SettingsDefaults,
        defaults.as_ref(),
    );
    publish!(SettingsProjectDefaults, ?defaults_project);
    publish!(
        SettingsIndexing,
        ScopedSettings {
            global: indexing_global.ok().map(|item| item.0),
            project: indexing_project.ok().map(|item| item.0)
        }
    );
    publish!(
        SettingsCoordination,
        ScopedSettings {
            global: coordination_global.ok().map(|item| item.0),
            project: coordination_project.ok().map(|item| item.0)
        }
    );
    publish!(SettingsSkills, ? settings_config::skills_projection(&app).await);
    publish!(SettingsTrajectory, ?trajectory);
    publish!(SettingsBrowser, browser);
    publish!(SettingsWebSearch, search.event_projection());
    let privacy_policy = privacy::privacy_policy_projection(&app, true).await;
    replace(gcx, generation, workspace, Topic::SettingsPrivacyPolicy, privacy_policy.as_ref());
    publish!(
        SettingsPrivacyStatus,
        privacy::privacy_status_projection(&app)
    );
    let project_information = match root {
        Some(root) => tokio::fs::read_to_string(root.join(".refact/project_information.yaml"))
            .await
            .ok()
            .and_then(|text| {
                serde_yaml::from_str::<
                    crate::yaml_configs::project_information::ProjectInformationConfig,
                >(&text)
                .ok()
            })
            .unwrap_or_default(),
        None => Default::default(),
    };
    publish!(SettingsProjectInformation, project_information);
    publish!(
        SettingsProjectConfigs,
        project_configs::project_configs_projection(root.and(registry.as_ref()), false)
    );
    publish!(
        CatalogCustomization,
        ? customization::customization_catalog_projection(registry.as_ref(), &gcx.config_dir, root).await
    );
    let tools = at_tools::tools_projection(gcx.clone()).await;
    publish!(CatalogTools, tools);
    publish!(
        CatalogCommands,
        at_commands::commands_projection(app.clone()).await
    );
    crate::ext::hooks_catalog::refresh_hook_catalog(app, generation, workspace).await;
    let providers = gcx.providers.read().await;
    publish!(
        CatalogModels,
        crate::providers::http::models_projection(&providers)
    );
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
