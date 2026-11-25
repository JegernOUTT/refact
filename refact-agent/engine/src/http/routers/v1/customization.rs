use axum::response::Result;
use axum::extract::State;
use hyper::{Body, Response, StatusCode};
use serde::Serialize;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::yaml_configs::customization_registry::get_project_registry;

#[derive(Serialize)]
struct SystemPromptCompat {
    text: String,
    description: String,
    show: &'static str,
}

#[derive(Default, Serialize)]
pub(crate) struct CustomizationProjection {
    system_prompts: std::collections::BTreeMap<String, SystemPromptCompat>,
    toolbox_commands: std::collections::BTreeMap<
        String,
        crate::yaml_configs::customization_types::ToolboxCommandConfig,
    >,
    code_lens: std::collections::BTreeMap<
        String,
        crate::yaml_configs::customization_types::CodeLensConfig,
    >,
}

pub(crate) fn customization_projection(
    registry: Option<&crate::yaml_configs::customization_types::ProjectRegistry>,
    prompt_text: bool,
) -> CustomizationProjection {
    let mut output = CustomizationProjection::default();
    if let Some(registry) = registry {
        for (id, mode) in &registry.modes {
            if prompt_text || !mode.specific {
                output.system_prompts.insert(
                    id.clone(),
                    SystemPromptCompat {
                        text: if prompt_text {
                            mode.prompt.clone()
                        } else {
                            String::new()
                        },
                        description: mode.description.clone(),
                        show: if mode.specific { "never" } else { "always" },
                    },
                );
            }
        }
        output.toolbox_commands.extend(
            registry
                .toolbox_commands
                .iter()
                .map(|(id, cmd)| (id.clone(), cmd.clone())),
        );
        output.code_lens.extend(
            registry
                .code_lens
                .iter()
                .map(|(id, lens)| (id.clone(), lens.clone())),
        );
    }
    output
}

pub(crate) async fn customization_catalog_projection(
    registry: Option<&crate::yaml_configs::customization_types::ProjectRegistry>,
    config_dir: &std::path::Path,
    root: Option<&std::path::Path>,
) -> Result<impl Serialize, String> {
    #[derive(Serialize)]
    struct ToolboxSummary {
        id: String,
        description: String,
        selection_needed: Option<(usize, usize)>,
        selection_unwanted: bool,
        insert_at_cursor: bool,
    }
    #[derive(Serialize)]
    struct CodeLensSummary {
        id: String,
        label: String,
        auto_submit: bool,
        new_tab: bool,
    }
    #[derive(Serialize)]
    struct Catalog {
        system_prompts: std::collections::BTreeMap<String, SystemPromptCompat>,
        toolbox_commands: std::collections::BTreeMap<String, ToolboxSummary>,
        code_lens: std::collections::BTreeMap<String, CodeLensSummary>,
        registry: super::customization_editor::RegistrySummary,
    }

    let registry = registry
        .cloned()
        .ok_or_else(|| "customization registry unavailable".to_string())?;
    let config_dir = config_dir.to_owned();
    let root = root.map(std::path::Path::to_owned);
    tokio::task::spawn_blocking(move || Catalog {
        system_prompts: registry
            .modes
            .iter()
            .filter(|(_, mode)| !mode.specific)
            .map(|(id, mode)| {
                (
                    id.clone(),
                    SystemPromptCompat {
                        text: String::new(),
                        description: mode.description.chars().take(256).collect(),
                        show: "always",
                    },
                )
            })
            .collect(),
        toolbox_commands: registry
            .toolbox_commands
            .iter()
            .map(|(id, command)| {
                (
                    id.clone(),
                    ToolboxSummary {
                        id: command.id.clone(),
                        description: command.description.chars().take(256).collect(),
                        selection_needed: command.selection_needed,
                        selection_unwanted: command.selection_unwanted,
                        insert_at_cursor: command.insert_at_cursor,
                    },
                )
            })
            .collect(),
        code_lens: registry
            .code_lens
            .iter()
            .map(|(id, lens)| {
                (
                    id.clone(),
                    CodeLensSummary {
                        id: lens.id.clone(),
                        label: lens.label.chars().take(256).collect(),
                        auto_submit: lens.auto_submit,
                        new_tab: lens.new_tab,
                    },
                )
            })
            .collect(),
        registry: super::customization_editor::registry_summary(
            &registry,
            &config_dir,
            root.as_deref(),
        ),
    })
    .await
    .map_err(|err| err.to_string())
}

pub async fn handle_v1_config_path(
    State(app): State<AppState>,
    _body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let global_context = app.gcx.clone();
    let config_dir = global_context.config_dir.clone();
    Ok(Response::builder()
        .status(StatusCode::OK)
        .body(Body::from(config_dir.to_string_lossy().to_string()))
        .unwrap())
}

pub async fn handle_v1_customization(
    State(app): State<AppState>,
    _body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let global_context = app.gcx.clone();
    let registry = get_project_registry(global_context.clone()).await;

    #[derive(Serialize)]
    struct LegacyResponse {
        #[serde(flatten)]
        customization: CustomizationProjection,
        error_log: Vec<String>,
    }
    let response = LegacyResponse {
        customization: customization_projection(registry.as_ref(), true),
        error_log: registry.as_ref().map_or_else(Vec::new, |registry| {
            registry
                .errors
                .iter()
                .map(|error| format!("{}: {}", error.file_path, error.error))
                .collect()
        }),
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .body(Body::from(serde_json::to_string_pretty(&response).unwrap()))
        .unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml_configs::customization_types::ProjectRegistry;
    use serde_json::{json, Value};

    #[tokio::test]
    async fn customization_catalog_exposes_metadata_but_not_editor_documents() {
        let config_dir = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let modes_dir = config_dir.path().join("modes");
        std::fs::create_dir(&modes_dir).unwrap();
        std::fs::write(modes_dir.join("agent.yaml"), "SECRET_YAML").unwrap();
        let mut registry = ProjectRegistry::default();
        registry.modes.insert(
            "agent".into(),
            serde_json::from_value(json!({
                "id": "agent", "schema_version": 1, "title": "Agent", "prompt": "SECRET_PROMPT"
            }))
            .unwrap(),
        );
        registry.toolbox_commands.insert("review".into(), serde_json::from_value(json!({
            "id": "review", "schema_version": 1, "messages": [{"role":"user","content":"SECRET_MESSAGE"}]
        })).unwrap());
        let projection = customization_catalog_projection(
            Some(&registry),
            config_dir.path(),
            Some(project.path()),
        )
        .await
        .unwrap();
        let snapshot = serde_json::to_value(projection).unwrap();
        assert_eq!(snapshot["system_prompts"]["agent"]["text"], "");
        assert_eq!(snapshot["toolbox_commands"]["review"]["id"], "review");
        assert_eq!(snapshot["registry"]["modes"][0]["title"], "Agent");
        assert!(snapshot["registry"]["modes"][0]["global_revision"].is_string());
        assert_eq!(
            snapshot["registry"]["modes"][0]["local_revision"],
            Value::Null
        );
        assert!(snapshot["registry"]["project_revision"].is_string());
        let wire = snapshot.to_string();
        assert!(!wire.contains("SECRET_"));
        assert!(!wire.contains(config_dir.path().to_str().unwrap()));
        assert!(!wire.contains(project.path().to_str().unwrap()));
    }
}
