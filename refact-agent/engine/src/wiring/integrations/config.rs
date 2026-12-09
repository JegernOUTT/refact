//! Integration configuration that the rest of core reads directly: where integration configs
//! live, the variables and secrets substituted into them, the catalog rows the runtime lists, how
//! an MCP config path names its server and its tools, and how a command's output is reported. The
//! integrations runtime re-exports these, so both sides agree on them.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;

use crate::custom_error::YamlError;
use crate::files_correction::canonicalize_normalized_path;
use crate::global_context::GlobalContext;

#[derive(Serialize, Default, Debug, Clone)]
pub struct IntegrationRecord {
    pub project_path: String,
    pub integr_name: String,
    pub integr_config_path: String,
    pub integr_config_exists: bool,
    pub icon_path: String,
    pub on_your_laptop: bool,
    pub when_isolated: bool,
    pub ask_user: Vec<String>,
    pub deny: Vec<String>,
    #[serde(skip_serializing)]
    pub config_unparsed: serde_json::Value,
}

#[derive(Serialize, Default)]
pub struct IntegrationResult {
    pub integrations: Vec<IntegrationRecord>,
    pub error_log: Vec<YamlError>,
}

pub async fn get_vars_for_replacements(
    gcx: Arc<GlobalContext>,
    error_log: &mut Vec<YamlError>,
) -> HashMap<String, String> {
    let (config_dir, variables_yaml, secrets_yaml) = {
        (
            gcx.config_dir.clone(),
            gcx.cmdline.variables_yaml.clone(),
            gcx.cmdline.secrets_yaml.clone(),
        )
    };
    let variables_yaml_path = if variables_yaml.is_empty() {
        config_dir.join("variables.yaml")
    } else {
        crate::files_correction::canonical_path(&variables_yaml)
    };
    let secrets_yaml_path = if secrets_yaml.is_empty() {
        config_dir.join("secrets.yaml")
    } else {
        crate::files_correction::canonical_path(&secrets_yaml)
    };
    let mut variables = HashMap::new();

    // Helper function to read and parse a YAML file
    async fn read_and_parse_yaml(
        path: &PathBuf,
        error_log: &mut Vec<YamlError>,
    ) -> Result<HashMap<String, String>, ()> {
        if !path.exists() {
            return Ok(HashMap::new());
        }

        match fs::read_to_string(path) {
            Ok(content) => match serde_yaml::from_str::<HashMap<String, String>>(&content) {
                Ok(parsed_yaml) => Ok(parsed_yaml),
                Err(e) => {
                    tracing::warn!("Failed to parse {}: {}", path.display(), e);
                    error_log.push(YamlError {
                        path: path.to_string_lossy().to_string(),
                        error_line: e.location().map(|loc| loc.line()).unwrap_or(0),
                        error_msg: format!("Failed to parse {}: {}", path.display(), e),
                    });
                    Err(())
                }
            },
            Err(e) => {
                tracing::info!("Failed to read {}: {}", path.display(), e);
                error_log.push(YamlError {
                    path: path.to_string_lossy().to_string(),
                    error_line: 0,
                    error_msg: format!("Failed to read {}: {}", path.display(), e),
                });
                Err(())
            }
        }
    }

    // Read and parse secrets.yaml
    if let Ok(secrets_yaml) = read_and_parse_yaml(&secrets_yaml_path, error_log).await {
        variables.extend(secrets_yaml);
    }

    // Read and parse variables.yaml
    if let Ok(variables_yaml) = read_and_parse_yaml(&variables_yaml_path, error_log).await {
        variables.extend(variables_yaml);
    }

    variables
}

pub async fn get_public_vars_for_replacements(
    gcx: Arc<GlobalContext>,
    error_log: &mut Vec<YamlError>,
) -> HashMap<String, String> {
    let config_dir = gcx.config_dir.clone();
    let variables_yaml = gcx.cmdline.variables_yaml.clone();
    let variables_yaml_path = if variables_yaml.is_empty() {
        config_dir.join("variables.yaml")
    } else {
        crate::files_correction::canonical_path(&variables_yaml)
    };
    let mut variables = HashMap::new();

    // Helper function to read and parse a YAML file
    async fn read_and_parse_yaml(
        path: &PathBuf,
        error_log: &mut Vec<YamlError>,
    ) -> Result<HashMap<String, String>, ()> {
        if !path.exists() {
            return Ok(HashMap::new());
        }

        match fs::read_to_string(path) {
            Ok(content) => match serde_yaml::from_str::<HashMap<String, String>>(&content) {
                Ok(parsed_yaml) => Ok(parsed_yaml),
                Err(e) => {
                    tracing::warn!("Failed to parse {}: {}", path.display(), e);
                    error_log.push(YamlError {
                        path: path.to_string_lossy().to_string(),
                        error_line: e.location().map(|loc| loc.line()).unwrap_or(0),
                        error_msg: format!("Failed to parse {}: {}", path.display(), e),
                    });
                    Err(())
                }
            },
            Err(e) => {
                tracing::info!("Failed to read {}: {}", path.display(), e);
                error_log.push(YamlError {
                    path: path.to_string_lossy().to_string(),
                    error_line: 0,
                    error_msg: format!("Failed to read {}: {}", path.display(), e),
                });
                Err(())
            }
        }
    }

    // Read and parse variables.yaml
    if let Ok(variables_yaml) = read_and_parse_yaml(&variables_yaml_path, error_log).await {
        variables.extend(variables_yaml);
    }

    variables
}

pub async fn get_config_dirs(
    gcx: Arc<GlobalContext>,
    current_project_path: &Option<PathBuf>,
) -> (Vec<PathBuf>, PathBuf) {
    let (global_config_dir, workspace_folders_arc, workspace_vcs_roots_arc, _integrations_yaml) = {
        (
            gcx.config_dir.clone(),
            gcx.documents_state.workspace_folders.clone(),
            gcx.documents_state.workspace_vcs_roots.clone(),
            gcx.cmdline.integrations_yaml.clone(),
        )
    };

    let raw_workspace_folders = workspace_folders_arc.lock().unwrap().clone();
    let mut workspace_folders = raw_workspace_folders
        .into_iter()
        .map(canonicalize_normalized_path)
        .collect::<Vec<_>>();
    if let Some(current_project_path) = current_project_path {
        workspace_folders = workspace_folders
            .into_iter()
            .filter(|folder| current_project_path.starts_with(&folder))
            .collect::<Vec<_>>();
    }
    let raw_workspace_vcs_roots = workspace_vcs_roots_arc.lock().unwrap().clone();
    let workspace_vcs_roots = raw_workspace_vcs_roots
        .into_iter()
        .map(canonicalize_normalized_path)
        .collect::<Vec<_>>();

    let mut config_dirs = Vec::new();

    for folder in workspace_folders {
        let vcs_roots: Vec<PathBuf> = workspace_vcs_roots
            .iter()
            .filter(|root| root.starts_with(&folder))
            .cloned()
            .collect();

        if !vcs_roots.is_empty() {
            // it has any workspace_vcs_roots => take them as projects
            for root in vcs_roots {
                config_dirs.push(root.join(".refact"));
            }
        } else {
            // it doesn't => use workspace_folder itself
            // probably we see this because it's a new project that doesn't have version control yet, but added to the workspace already
            config_dirs.push(folder.join(".refact"));
        }
    }

    config_dirs.sort();
    (config_dirs, global_config_dir)
}

pub fn server_name_from_config_path(config_path: &str) -> String {
    let stem = std::path::Path::new(config_path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| config_path.to_string());
    for prefix in ["mcp_http_", "mcp_sse_", "mcp_stdio_", "mcp_"] {
        if let Some(rest) = stem.strip_prefix(prefix) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    stem
}

pub fn go_to_configuration_message(integration_name: &str) -> String {
    format!("🧩 for configuration go to SETTINGS:{integration_name}")
}

/// Server prefix used for model-facing tool names, derived from the config
/// filename. stdio configs keep the historical short form
/// (`mcp_stdio_github.yaml` -> `mcp_github`); remote configs keep their full
/// stem (`mcp_http_github.yaml` -> `mcp_http_github`) so a stdio and a remote
/// config for the same server never publish colliding tool names.
pub fn tool_name_server_prefix(config_path: &str) -> String {
    let yaml_name = std::path::Path::new(config_path)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");
    if let Some(stripped) = yaml_name.strip_prefix("mcp_stdio_") {
        return format!("mcp_{}", stripped);
    }
    yaml_name.to_string()
}

/// A command's output as the cmdline integrations and the shell tool report it.
pub fn format_cmdline_output(stdout_out: &str, stderr_out: &str) -> String {
    let mut out = String::new();
    if !stdout_out.is_empty() && stderr_out.is_empty() {
        // special case: just clean output, nice
        out.push_str(&format!("{}\n\n", stdout_out));
    } else {
        if !stdout_out.is_empty() {
            out.push_str(&format!("STDOUT\n```\n{}```\n\n", stdout_out));
        }
        if !stderr_out.is_empty() {
            out.push_str(&format!("STDERR\n```\n{}```\n\n", stderr_out));
        }
        if stdout_out.is_empty() && stderr_out.is_empty() {
            out.push_str(&format!("Nothing in STDOUT/STDERR\n\n"));
        }
    }
    out
}
