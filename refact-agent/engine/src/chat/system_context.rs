use std::path::{Path, PathBuf};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};
use regex::Regex;
use git2::Repository;

use crate::at_commands::at_tree::TreeNode;
use crate::call_validation::{ChatMessage, ChatContent, ContextFile};
use crate::files_correction::{get_unscoped_project_dirs, paths_from_anywhere};
use crate::memories::MemoRecord;
use crate::yaml_configs::project_information::{load_project_information_config, override_key};

pub const PROJECT_CONTEXT_MARKER: &str = "project_context";
use crate::files_in_workspace::detect_vcs_for_a_file_path;
use crate::global_context::GlobalContext;
use crate::git::operations::{get_git_remotes, get_diff_statuses};

const INSTRUCTION_FILE_PATTERNS: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "GEMINI.md",
    ".cursorrules",
    "global_rules.md",
    "copilot-instructions.md",
    ".aider.conf.yml",
    "REFACT.md",
];

const RECURSIVE_SEARCH_SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "build",
    "dist",
    "out",
    "__pycache__",
    "venv",
    "env",
    "vendor",
    "coverage",
    "eggs",
    "*.egg-info",
];

const RECURSIVE_SEARCH_MAX_DEPTH: usize = 5;

const INSTRUCTION_DIR_PATTERNS: &[(&str, &[&str])] = &[
    (".cursor/rules", &["*.mdc", "*.md"]),
    (".windsurf/rules", &["*.md"]),
    (".github", &["copilot-instructions.md"]),
    (".github/instructions", &["*.instructions.md"]),
    (".claude", &["settings.json", "settings.local.json"]),
    (".refact", &["instructions.md"]),
    // VSCode - all shareable configs
    (
        ".vscode",
        &[
            "settings.json",
            "launch.json",
            "tasks.json",
            "extensions.json",
        ],
    ),
    // JetBrains IDEs - shareable configs + workspace.xml (filtered)
    (
        ".idea",
        &[
            "workspace.xml",
            "vcs.xml",
            "misc.xml",
            "modules.xml",
            "compiler.xml",
            "encodings.xml",
            "jarRepositories.xml",
        ],
    ),
    (".idea/runConfigurations", &["*.xml"]),
    (".idea/codeStyles", &["*.xml"]),
    (".idea/inspectionProfiles", &["*.xml"]),
    // Other IDEs
    (".zed", &["settings.json"]),
    (".fleet", &["settings.json"]),
];

const ENV_MARKERS: &[(&str, &str, &str)] = &[
    // Python
    ("venv", "python_venv", "Python virtual environment"),
    (".venv", "python_venv", "Python virtual environment"),
    (
        "env",
        "python_venv",
        "Python virtual environment (generic name)",
    ),
    (".env", "python_venv", "Python virtual environment (hidden)"),
    ("poetry.lock", "poetry", "Poetry dependency manager"),
    (
        "pyproject.toml",
        "python_project",
        "Python project (PEP 517/518)",
    ),
    ("Pipfile", "pipenv", "Pipenv environment"),
    ("Pipfile.lock", "pipenv", "Pipenv environment"),
    ("requirements.txt", "pip", "Pip requirements"),
    ("setup.py", "python_setuptools", "Python setuptools project"),
    ("conda-meta", "conda", "Conda environment"),
    (".python-version", "pyenv", "Pyenv version file"),
    ("uv.lock", "uv", "UV package manager"),
    // JavaScript/TypeScript/Node
    ("node_modules", "nodejs", "Node.js modules"),
    ("package.json", "nodejs", "Node.js project"),
    ("package-lock.json", "npm", "NPM package manager"),
    ("yarn.lock", "yarn", "Yarn package manager"),
    ("pnpm-lock.yaml", "pnpm", "PNPM package manager"),
    ("bun.lockb", "bun", "Bun runtime"),
    (".nvmrc", "nvm", "Node Version Manager"),
    (".node-version", "nodenv", "Node version file"),
    ("deno.json", "deno", "Deno runtime"),
    ("deno.lock", "deno", "Deno runtime"),
    // Rust
    ("Cargo.toml", "cargo", "Rust/Cargo project"),
    ("Cargo.lock", "cargo", "Rust/Cargo project"),
    ("rust-toolchain.toml", "rustup", "Rust toolchain"),
    ("rust-toolchain", "rustup", "Rust toolchain"),
    // Go
    ("go.mod", "go_modules", "Go modules"),
    ("go.sum", "go_modules", "Go modules"),
    ("Gopkg.toml", "go_dep", "Go dep (legacy)"),
    // Java/JVM
    ("pom.xml", "maven", "Maven project"),
    ("build.gradle", "gradle", "Gradle project"),
    ("build.gradle.kts", "gradle_kotlin", "Gradle Kotlin DSL"),
    ("gradlew", "gradle", "Gradle wrapper"),
    (".mvn", "maven", "Maven wrapper"),
    ("build.sbt", "sbt", "SBT (Scala) project"),
    // Ruby
    ("Gemfile", "bundler", "Ruby Bundler"),
    ("Gemfile.lock", "bundler", "Ruby Bundler"),
    (".ruby-version", "rbenv", "Ruby version file"),
    (".rvmrc", "rvm", "RVM configuration"),
    // PHP
    ("composer.json", "composer", "PHP Composer"),
    ("composer.lock", "composer", "PHP Composer"),
    // .NET
    ("*.csproj", "dotnet", ".NET project"),
    ("*.fsproj", "dotnet", "F# project"),
    ("*.sln", "dotnet", ".NET solution"),
    ("nuget.config", "nuget", "NuGet configuration"),
    ("global.json", "dotnet", ".NET SDK version"),
    // Elixir
    ("mix.exs", "mix", "Elixir Mix project"),
    ("mix.lock", "mix", "Elixir Mix project"),
    // Docker/Containers
    ("Dockerfile", "docker", "Docker container"),
    ("docker-compose.yml", "docker_compose", "Docker Compose"),
    ("docker-compose.yaml", "docker_compose", "Docker Compose"),
    ("compose.yml", "docker_compose", "Docker Compose"),
    ("compose.yaml", "docker_compose", "Docker Compose"),
    (".devcontainer", "devcontainer", "Dev Container"),
    ("devcontainer.json", "devcontainer", "Dev Container"),
    // Build/Task runners
    ("Makefile", "make", "Make build system"),
    ("CMakeLists.txt", "cmake", "CMake build system"),
    ("justfile", "just", "Just command runner"),
    ("Taskfile.yml", "task", "Task runner"),
    // CI/CD
    (".github/workflows", "github_actions", "GitHub Actions"),
    (".gitlab-ci.yml", "gitlab_ci", "GitLab CI"),
    ("Jenkinsfile", "jenkins", "Jenkins pipeline"),
    (".circleci", "circleci", "CircleCI"),
    (".travis.yml", "travis", "Travis CI"),
];

const CONFIG_FILES: &[&str] = &[
    ".editorconfig",
    ".prettierrc",
    ".prettierrc.json",
    ".prettierrc.yml",
    ".eslintrc",
    ".eslintrc.json",
    ".eslintrc.yml",
    "eslint.config.js",
    "eslint.config.mjs",
    ".stylelintrc",
    "tsconfig.json",
    "jsconfig.json",
    "biome.json",
    ".pre-commit-config.yaml",
    ".commitlintrc",
    ".husky",
    ".lintstagedrc",
    "jest.config.js",
    "jest.config.ts",
    "vitest.config.ts",
    "pytest.ini",
    "setup.cfg",
    "tox.ini",
    ".coveragerc",
    "karma.conf.js",
    "cypress.config.js",
    "playwright.config.ts",
    "mkdocs.yml",
    "docusaurus.config.js",
    "vuepress.config.js",
    "book.toml",
    "webpack.config.js",
    "vite.config.ts",
    "vite.config.js",
    "rollup.config.js",
    "esbuild.config.js",
    "turbo.json",
    "nx.json",
    "lerna.json",
    ".env.example",
    ".env.template",
    ".env.local.example",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemInfo {
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub username: String,
    pub hostname: String,
    pub home_dir: String,
    pub current_dir: String,
    pub datetime_local: String,
    pub datetime_utc: String,
    pub timezone: String,
    pub shell: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedEnvironment {
    pub env_type: String,
    pub description: String,
    pub path: String,
    pub is_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstructionFile {
    pub file_name: String,
    pub file_path: String,
    pub source_tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processed_content: Option<String>,
    #[serde(skip)]
    pub importance: u8,
    #[serde(skip)]
    pub max_chars: Option<usize>,
}

const PARENT_DIR_SEARCH_MAX_DEPTH: usize = 10;

fn determine_importance(file_name: &str) -> u8 {
    match file_name {
        "AGENTS.md" | "CLAUDE.md" | "REFACT.md" => 0,
        "GEMINI.md" | ".cursorrules" | "global_rules.md" | "copilot-instructions.md" => 1,
        _ => 2,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub file_name: String,
    pub file_path: String,
    pub category: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitInfo {
    pub vcs_type: String,
    pub repo_root: String,
    pub current_branch: Option<String>,
    pub branches: Vec<String>,
    pub remotes: Vec<(String, String)>,
    pub staged_files: Vec<String>,
    pub modified_files: Vec<String>,
    pub untracked_files: Vec<String>,
    pub is_dirty: bool,
}

impl GitInfo {
    pub fn to_prompt_string(&self) -> String {
        let mut lines = Vec::new();

        if let Some(ref branch) = self.current_branch {
            lines.push(format!("**Current Branch**: `{}`", branch));
        }

        if !self.branches.is_empty() {
            let other_branches: Vec<_> = self
                .branches
                .iter()
                .filter(|b| Some(*b) != self.current_branch.as_ref())
                .take(10)
                .collect();
            if !other_branches.is_empty() {
                let branch_list = other_branches
                    .iter()
                    .map(|b| format!("`{}`", b))
                    .collect::<Vec<_>>()
                    .join(", ");
                let suffix = if self.branches.len() > 11 {
                    format!(" (+{} more)", self.branches.len() - 11)
                } else {
                    String::new()
                };
                lines.push(format!("**Other Branches**: {}{}", branch_list, suffix));
            }
        }

        if !self.remotes.is_empty() {
            let remote_list = self
                .remotes
                .iter()
                .map(|(name, url)| format!("`{}` → {}", name, url))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("**Remotes**: {}", remote_list));
        }

        if !self.staged_files.is_empty() {
            lines.push(format!(
                "**Staged** ({} files): {}",
                self.staged_files.len(),
                format_file_list(&self.staged_files, 5)
            ));
        }

        if !self.modified_files.is_empty() {
            lines.push(format!(
                "**Modified** ({} files): {}",
                self.modified_files.len(),
                format_file_list(&self.modified_files, 5)
            ));
        }

        if !self.untracked_files.is_empty() {
            lines.push(format!(
                "**Untracked** ({} files): {}",
                self.untracked_files.len(),
                format_file_list(&self.untracked_files, 5)
            ));
        }

        if self.staged_files.is_empty()
            && self.modified_files.is_empty()
            && self.untracked_files.is_empty()
        {
            lines.push("**Status**: Clean working directory".to_string());
        }

        lines.join("\n")
    }
}

fn format_file_list(files: &[String], max_show: usize) -> String {
    let shown: Vec<_> = files
        .iter()
        .take(max_show)
        .map(|f| format!("`{}`", f))
        .collect();
    let remaining = files.len().saturating_sub(max_show);
    if remaining > 0 {
        format!("{} (+{} more)", shown.join(", "), remaining)
    } else {
        shown.join(", ")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemContext {
    pub system_info: SystemInfo,
    pub detected_environments: Vec<DetectedEnvironment>,
    pub instruction_files: Vec<InstructionFile>,
    pub project_configs: Vec<ProjectConfig>,
    pub project_tree: Option<String>,
    pub environment_instructions: String,
    pub git_info: Vec<GitInfo>,
    pub memories: Vec<MemoRecord>,
}

impl SystemInfo {
    pub fn gather() -> Self {
        let os = std::env::consts::OS.to_string();
        let arch = std::env::consts::ARCH.to_string();
        let os_version = Self::get_os_version();
        let username = Self::get_username();
        let hostname = Self::get_hostname();
        let home_dir = home::home_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let current_dir = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let now_local = Local::now();
        let now_utc = Utc::now();

        SystemInfo {
            os,
            os_version,
            arch,
            username,
            hostname,
            home_dir,
            current_dir,
            datetime_local: now_local.format("%Y-%m-%d %H:%M:%S").to_string(),
            datetime_utc: now_utc.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
            timezone: now_local.format("%Z").to_string(),
            shell: std::env::var("SHELL")
                .ok()
                .or_else(|| std::env::var("COMSPEC").ok()),
        }
    }

    fn get_os_version() -> String {
        #[cfg(target_os = "linux")]
        {
            if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
                for line in content.lines() {
                    if line.starts_with("PRETTY_NAME=") {
                        return line
                            .trim_start_matches("PRETTY_NAME=")
                            .trim_matches('"')
                            .to_string();
                    }
                }
            }
            "Linux".to_string()
        }
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("sw_vers")
                .arg("-productVersion")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|v| format!("macOS {}", v.trim()))
                .unwrap_or_else(|| "macOS".to_string())
        }
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("cmd")
                .args(["/c", "ver"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|v| v.trim().to_string())
                .unwrap_or_else(|| "Windows".to_string())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            "Unknown".to_string()
        }
    }

    fn get_username() -> String {
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| "unknown".to_string())
    }

    fn get_hostname() -> String {
        hostname::get()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_else(|| "unknown".to_string())
    }

    pub fn to_prompt_string(&self) -> String {
        let mut lines = vec![
            "## System Information".to_string(),
            format!("- **OS**: {} ({})", self.os_version, self.arch),
            format!("- **User**: {}@{}", self.username, self.hostname),
            format!(
                "- **DateTime**: {} ({})",
                self.datetime_local, self.timezone
            ),
        ];
        if let Some(shell) = &self.shell {
            lines.push(format!("- **Shell**: {}", shell));
        }
        lines.join("\n")
    }
}

pub async fn detect_environments(project_dirs: &[PathBuf]) -> Vec<DetectedEnvironment> {
    let mut environments = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for project_dir in project_dirs {
        for (marker, env_type, description) in ENV_MARKERS {
            let marker_path = project_dir.join(marker);
            let exists = if marker.contains('*') {
                if let Ok(entries) = std::fs::read_dir(project_dir) {
                    entries.filter_map(|e| e.ok()).any(|entry| {
                        let name = entry.file_name().to_string_lossy().to_string();
                        glob_match(marker, &name)
                    })
                } else {
                    false
                }
            } else {
                marker_path.exists()
            };

            if exists {
                let path_str = marker_path.to_string_lossy().to_string();
                let key = format!("{}:{}", env_type, project_dir.display());

                if !seen.contains(&key) {
                    seen.insert(key);
                    let is_active = check_env_active(env_type, &marker_path);
                    environments.push(DetectedEnvironment {
                        env_type: env_type.to_string(),
                        description: description.to_string(),
                        path: path_str,
                        is_active,
                    });
                }
            }
        }
    }

    environments.sort_by(|a, b| a.env_type.cmp(&b.env_type));
    environments
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix("*.") {
        return text.ends_with(&format!(".{}", suffix));
    }
    if let Some(prefix) = pattern.strip_suffix("*") {
        return text.starts_with(prefix);
    }
    pattern == text
}

fn check_env_active(env_type: &str, marker_path: &Path) -> bool {
    match env_type {
        "python_venv" => {
            if let Ok(venv) = std::env::var("VIRTUAL_ENV") {
                let venv_path = PathBuf::from(&venv);
                if let Some(parent) = marker_path.parent() {
                    return venv_path == parent.join(marker_path.file_name().unwrap_or_default())
                        || venv_path == *marker_path;
                }
            }
            false
        }
        "conda" => std::env::var("CONDA_DEFAULT_ENV").is_ok(),
        _ => false,
    }
}

const MAX_WORKSPACE_XML_CHARS: usize = 15_000;

fn extract_workspace_xml_important_parts(content: &str) -> Option<String> {
    let mut configs = Vec::new();

    let pattern = r#"<component\s+name\s*=\s*"RunManager"[^>]*>[\s\S]*?</component>"#;
    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(_) => return None,
    };

    if let Some(run_manager_match) = re.find(content) {
        let run_manager_xml = run_manager_match.as_str();

        let config_pattern = r#"<configuration[^>]*>[\s\S]*?</configuration>"#;
        if let Ok(config_re) = Regex::new(config_pattern) {
            for config_match in config_re.find_iter(run_manager_xml) {
                let config = config_match.as_str();

                if config.contains(r#"default="true""#) || config.contains(r#"temporary="true""#) {
                    continue;
                }

                if let Some(parsed) = parse_run_configuration(config) {
                    configs.push(parsed);
                }
            }
        }

        if configs.is_empty() {
            return None;
        }

        let mut result = String::from("# IDE Run Configurations\nconfigurations:\n");

        for cfg in &configs {
            if result.len() >= MAX_WORKSPACE_XML_CHARS {
                result.push_str(&format!(
                    "  # ... and {} more configurations\n",
                    configs.len() - configs.iter().position(|c| c.name == cfg.name).unwrap_or(0)
                ));
                break;
            }

            result.push_str(&format!("  - name: {}\n", cfg.name));

            let env_prefix: String = cfg
                .envs
                .iter()
                .filter(|(k, _)| k != "PYTHONUNBUFFERED")
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join(" ");

            let command = if !env_prefix.is_empty() && !cfg.command.is_empty() {
                format!("{} {}", env_prefix, cfg.command)
            } else if !env_prefix.is_empty() {
                env_prefix
            } else {
                cfg.command.clone()
            };

            if !command.is_empty() {
                result.push_str(&format!("    command: {}\n", command));
            }
        }

        if result.len() > MAX_WORKSPACE_XML_CHARS {
            result.truncate(MAX_WORKSPACE_XML_CHARS);
            result.push_str("\n# [truncated]\n");
        }

        return Some(result);
    }

    None
}

struct RunConfig {
    name: String,
    command: String,
    envs: Vec<(String, String)>,
}

fn parse_run_configuration(config_xml: &str) -> Option<RunConfig> {
    let name = extract_xml_attr(config_xml, "name")?;
    let config_type = extract_xml_attr(config_xml, "type").unwrap_or_default();

    let mut command = String::new();
    let mut envs = Vec::new();

    if let Some(cmd) = extract_option_value(config_xml, "command") {
        command = cmd;
    }

    if let Ok(env_re) = Regex::new(r#"<env\s+name="([^"]*)"\s+value="([^"]*)"\s*/>"#) {
        for cap in env_re.captures_iter(config_xml) {
            if let (Some(k), Some(v)) = (cap.get(1), cap.get(2)) {
                envs.push((k.as_str().to_string(), v.as_str().to_string()));
            }
        }
    }

    if let Ok(envs_map_re) = Regex::new(r#"<envs>[\s\S]*?</envs>"#) {
        if let Some(envs_match) = envs_map_re.find(config_xml) {
            if let Ok(entry_re) = Regex::new(r#"<env\s+name="([^"]*)"\s+value="([^"]*)""#) {
                for cap in entry_re.captures_iter(envs_match.as_str()) {
                    if let (Some(k), Some(v)) = (cap.get(1), cap.get(2)) {
                        envs.push((k.as_str().to_string(), v.as_str().to_string()));
                    }
                }
            }
        }
    }

    if config_type.contains("Python") || config_type.contains("Django") {
        if let Some(script) = extract_option_value(config_xml, "SCRIPT_NAME") {
            command = script;
        }
        if let Some(params) = extract_option_value(config_xml, "PARAMETERS") {
            if !params.is_empty() {
                command = format!("{} {}", command, params).trim().to_string();
            }
        }
    }

    if config_type.contains("NodeJS") || config_type.contains("npm") {
        if let Some(script) = extract_option_value(config_xml, "node-parameters") {
            command = script;
        }
    }

    Some(RunConfig {
        name,
        command,
        envs,
    })
}

fn extract_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let pattern = format!(r#"{}="([^"]*)""#, regex::escape(attr));
    Regex::new(&pattern)
        .ok()
        .and_then(|re| re.captures(xml))
        .and_then(|cap| cap.get(1))
        .map(|m| m.as_str().to_string())
}

fn extract_option_value(xml: &str, option_name: &str) -> Option<String> {
    let pattern = format!(
        r#"<option\s+name="{}"\s+value="([^"]*)""#,
        regex::escape(option_name)
    );
    Regex::new(&pattern)
        .ok()
        .and_then(|re| re.captures(xml))
        .and_then(|cap| cap.get(1))
        .map(|m| m.as_str().to_string())
}

fn should_skip_dir(dir_name: &str) -> bool {
    if dir_name.starts_with('.') {
        return true;
    }
    for skip_pattern in RECURSIVE_SEARCH_SKIP_DIRS {
        if skip_pattern.starts_with("*.") {
            if let Some(suffix) = skip_pattern.strip_prefix("*.") {
                if dir_name.ends_with(suffix) {
                    return true;
                }
            }
        } else if dir_name == *skip_pattern {
            return true;
        }
    }
    false
}

fn find_instruction_files_recursive(
    dir: &Path,
    depth: usize,
    seen_paths: &mut std::collections::HashSet<String>,
    files: &mut Vec<InstructionFile>,
) {
    if depth > RECURSIVE_SEARCH_MAX_DEPTH {
        return;
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.filter_map(|e| e.ok()) {
        let entry_path = entry.path();
        let entry_name = entry.file_name().to_string_lossy().to_string();

        if entry_path.is_dir() {
            if !should_skip_dir(&entry_name) {
                find_instruction_files_recursive(&entry_path, depth + 1, seen_paths, files);
            }
        } else if entry_path.is_file() {
            for pattern in INSTRUCTION_FILE_PATTERNS {
                if entry_name == *pattern {
                    let path_str = entry_path.to_string_lossy().to_string();
                    if !seen_paths.contains(&path_str) {
                        seen_paths.insert(path_str.clone());
                        tracing::info!("Found instruction file (recursive): {}", path_str);
                        files.push(InstructionFile {
                            file_name: entry_name.clone(),
                            file_path: path_str,
                            source_tool: determine_tool_source(pattern),
                            processed_content: None,
                            importance: determine_importance(&entry_name),
                            max_chars: None,
                        });
                    }
                    break;
                }
            }
        }
    }
}

pub(crate) struct WorkspaceInstructionDiscovery {
    roots: Vec<PathBuf>,
    files: Vec<InstructionFile>,
    /// Committed bytes of the discovered files, used when a file vanishes before a newer
    /// discovery replaces this one.
    contents: HashMap<String, String>,
}

impl WorkspaceInstructionDiscovery {
    pub(crate) async fn collect(roots: Vec<PathBuf>) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || {
            let files = discover_workspace_instruction_files(&roots);
            let contents = files
                .iter()
                .filter_map(|file| {
                    let content = std::fs::read_to_string(&file.file_path).ok()?;
                    Some((file.file_path.clone(), content))
                })
                .collect();
            Self {
                roots,
                files,
                contents,
            }
        })
        .await
        .map_err(|error| error.to_string())
    }

    pub(crate) fn contents(&self) -> &HashMap<String, String> {
        &self.contents
    }
}

fn discover_workspace_instruction_files(project_dirs: &[PathBuf]) -> Vec<InstructionFile> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for project in project_dirs {
        find_instruction_files_recursive(project, 0, &mut seen, &mut files);
    }
    files
}

pub async fn find_instruction_files(project_dirs: &[PathBuf]) -> Vec<InstructionFile> {
    let roots = project_dirs.to_vec();
    let discovered = tokio::task::spawn_blocking(move || discover_workspace_instruction_files(&roots))
        .await.unwrap_or_default();
    complete_instruction_files(project_dirs, &discovered).await
}

async fn complete_instruction_files(project_dirs: &[PathBuf], discovered: &[InstructionFile]) -> Vec<InstructionFile> {
    let roots = project_dirs.to_vec();
    let discovered = discovered.to_vec();
    tokio::task::spawn_blocking(move || complete_instruction_files_blocking(&roots, discovered))
        .await.unwrap_or_default()
}

fn complete_instruction_files_blocking(project_dirs: &[PathBuf], discovered: Vec<InstructionFile>) -> Vec<InstructionFile> {
    let mut files = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut discovered = discovered.into_iter().peekable();
    for project_dir in project_dirs {
        while discovered.peek().is_some_and(|f| Path::new(&f.file_path).starts_with(project_dir)) {
            let file = discovered.next().unwrap();
            if seen_paths.insert(file.file_path.clone()) {
                files.push(file);
            }
        }

        for (dir_pattern, file_patterns) in INSTRUCTION_DIR_PATTERNS {
            let dir_path = project_dir.join(dir_pattern);
            if dir_path.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&dir_path) {
                    for entry in entries.filter_map(|e| e.ok()) {
                        let entry_name = entry.file_name().to_string_lossy().to_string();
                        for file_pattern in *file_patterns {
                            if glob_match(file_pattern, &entry_name) {
                                let file_path = entry.path();
                                let path_str = file_path.to_string_lossy().to_string();
                                if !seen_paths.contains(&path_str) && file_path.is_file() {
                                    seen_paths.insert(path_str.clone());

                                    let processed_content = if entry_name == "workspace.xml" {
                                        if let Ok(content) = std::fs::read_to_string(&file_path) {
                                            extract_workspace_xml_important_parts(&content)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };

                                    if entry_name == "workspace.xml" && processed_content.is_none()
                                    {
                                        continue;
                                    }

                                    tracing::info!(
                                        "Found instruction file (dir pattern {}): {}",
                                        dir_pattern,
                                        path_str
                                    );
                                    files.push(InstructionFile {
                                        file_name: entry_name.clone(),
                                        file_path: path_str.clone(),
                                        source_tool: determine_tool_source(dir_pattern),
                                        processed_content,
                                        importance: determine_importance(&entry_name),
                                        max_chars: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut current = project_dir.clone();
        for _ in 0..PARENT_DIR_SEARCH_MAX_DEPTH {
            if let Some(parent) = current.parent() {
                for pattern in INSTRUCTION_FILE_PATTERNS {
                    let file_path = parent.join(pattern);
                    if file_path.exists() && file_path.is_file() {
                        let path_str = file_path.to_string_lossy().to_string();
                        if !seen_paths.contains(&path_str) {
                            seen_paths.insert(path_str.clone());
                            tracing::info!("Found instruction file (parent dir): {}", path_str);
                            files.push(InstructionFile {
                                file_name: pattern.to_string(),
                                file_path: path_str,
                                source_tool: determine_tool_source(pattern),
                                processed_content: None,
                                importance: determine_importance(pattern),
                                max_chars: None,
                            });
                        }
                    }
                }
                current = parent.to_path_buf();
            } else {
                break;
            }
        }
    }

    files.sort_by_key(|f| f.importance);

    tracing::info!(
        "Instruction files search complete: found {} files total",
        files.len()
    );

    let original_count = files.len();
    let deduplicated = deduplicate_instruction_files_by_content(files);
    if deduplicated.len() < original_count {
        tracing::info!(
            "Deduplicated instruction files by content: {} -> {}",
            original_count,
            deduplicated.len()
        );
    }

    deduplicated
}

fn instruction_file_content_key(file: &InstructionFile) -> Option<String> {
    let content = if let Some(processed) = &file.processed_content {
        processed.clone()
    } else {
        std::fs::read_to_string(&file.file_path).ok()?
    };

    Some(content.replace("\r\n", "\n"))
}

fn deduplicate_instruction_files_by_content(files: Vec<InstructionFile>) -> Vec<InstructionFile> {
    let mut seen_content = HashSet::new();
    let mut deduplicated = Vec::new();

    for file in files {
        let Some(content_key) = instruction_file_content_key(&file) else {
            deduplicated.push(file);
            continue;
        };

        if seen_content.insert(content_key) {
            deduplicated.push(file);
        } else {
            tracing::info!(
                "Skipping duplicate instruction file by content: {}",
                file.file_path
            );
        }
    }

    deduplicated
}

fn determine_tool_source(pattern: &str) -> String {
    match pattern.to_lowercase().as_str() {
        "agents.md" => "universal".to_string(),
        "claude.md" | ".claude" => "claude_code".to_string(),
        "gemini.md" => "gemini".to_string(),
        ".cursorrules" | ".cursor/rules" => "cursor".to_string(),
        "global_rules.md" | ".windsurf/rules" => "windsurf".to_string(),
        "copilot-instructions.md" | ".github" | ".github/instructions" => {
            "github_copilot".to_string()
        }
        ".aider.conf.yml" => "aider".to_string(),
        "refact.md" | ".refact" => "refact".to_string(),
        _ => "unknown".to_string(),
    }
}

pub async fn find_project_configs(project_dirs: &[PathBuf]) -> Vec<ProjectConfig> {
    let mut configs = Vec::new();
    let mut seen_paths = std::collections::HashSet::new();

    for project_dir in project_dirs {
        for config_file in CONFIG_FILES {
            let file_path = project_dir.join(config_file);
            if file_path.exists() {
                let path_str = file_path.to_string_lossy().to_string();
                if !seen_paths.contains(&path_str) {
                    seen_paths.insert(path_str.clone());
                    configs.push(ProjectConfig {
                        file_name: config_file.to_string(),
                        file_path: path_str,
                        category: categorize_config(config_file),
                    });
                }
            }
        }
    }

    configs
}

fn categorize_config(file_name: &str) -> String {
    let lower = file_name.to_lowercase();
    if lower.contains("eslint")
        || lower.contains("prettier")
        || lower.contains("stylelint")
        || lower.contains("editorconfig")
        || lower.contains("biome")
    {
        "code_style".to_string()
    } else if lower.contains("jest")
        || lower.contains("vitest")
        || lower.contains("pytest")
        || lower.contains("coverage")
        || lower.contains("karma")
        || lower.contains("cypress")
        || lower.contains("playwright")
    {
        "testing".to_string()
    } else if lower.contains("webpack")
        || lower.contains("vite")
        || lower.contains("rollup")
        || lower.contains("esbuild")
        || lower.contains("turbo")
    {
        "build".to_string()
    } else if lower.contains("tsconfig") || lower.contains("jsconfig") {
        "typescript".to_string()
    } else if lower.contains("commit") || lower.contains("husky") || lower.contains("pre-commit") {
        "git_hooks".to_string()
    } else if lower.contains("mkdocs")
        || lower.contains("docusaurus")
        || lower.contains("book.toml")
    {
        "documentation".to_string()
    } else if lower.contains("env") {
        "environment".to_string()
    } else {
        "other".to_string()
    }
}

pub async fn gather_git_info(project_dirs: &[PathBuf]) -> Vec<GitInfo> {
    let mut git_infos = Vec::new();
    let mut seen_repos = std::collections::HashSet::new();

    for project_dir in project_dirs {
        if let Some((vcs_root, vcs_type)) = detect_vcs_for_a_file_path(project_dir).await {
            let root_str = vcs_root.to_string_lossy().to_string();
            if seen_repos.contains(&root_str) {
                continue;
            }
            seen_repos.insert(root_str.clone());

            if vcs_type != "git" {
                git_infos.push(GitInfo {
                    vcs_type: vcs_type.to_string(),
                    repo_root: root_str,
                    current_branch: None,
                    branches: vec![],
                    remotes: vec![],
                    staged_files: vec![],
                    modified_files: vec![],
                    untracked_files: vec![],
                    is_dirty: false,
                });
                continue;
            }

            match Repository::open(&vcs_root) {
                Ok(repo) => {
                    let current_branch = repo
                        .head()
                        .ok()
                        .and_then(|h| h.shorthand().map(String::from));

                    let branches = repo
                        .branches(Some(git2::BranchType::Local))
                        .map(|branches| {
                            branches
                                .filter_map(|b| b.ok())
                                .filter_map(|(branch, _)| {
                                    branch.name().ok().flatten().map(String::from)
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    let remotes = get_git_remotes(&vcs_root).unwrap_or_default();

                    let (staged, unstaged) =
                        get_diff_statuses(git2::StatusShow::IndexAndWorkdir, &repo, false)
                            .unwrap_or_default();

                    let staged_files: Vec<String> = staged
                        .iter()
                        .map(|f| f.relative_path.to_string_lossy().to_string())
                        .filter(|p| !path_starts_with_hidden(p))
                        .collect();

                    let mut modified_files = Vec::new();
                    let mut untracked_files = Vec::new();

                    for file in &unstaged {
                        let path_str = file.relative_path.to_string_lossy().to_string();
                        if path_starts_with_hidden(&path_str) {
                            continue;
                        }
                        match file.status {
                            crate::git::FileChangeStatus::ADDED => untracked_files.push(path_str),
                            _ => modified_files.push(path_str),
                        }
                    }

                    let is_dirty = !staged_files.is_empty() || !modified_files.is_empty();

                    tracing::info!(
                        "Git info for {}: branch={:?}, {} staged, {} modified, {} untracked",
                        root_str,
                        current_branch,
                        staged_files.len(),
                        modified_files.len(),
                        untracked_files.len()
                    );

                    git_infos.push(GitInfo {
                        vcs_type: "git".to_string(),
                        repo_root: root_str,
                        current_branch,
                        branches,
                        remotes,
                        staged_files,
                        modified_files,
                        untracked_files,
                        is_dirty,
                    });
                }
                Err(e) => {
                    tracing::warn!("Failed to open git repository at {}: {}", root_str, e);
                }
            }
        }
    }

    git_infos
}

pub fn generate_git_info_prompt(git_infos: &[GitInfo]) -> String {
    if git_infos.is_empty() {
        return String::new();
    }

    let mut lines = vec!["## Version Control".to_string()];

    for info in git_infos {
        if git_infos.len() > 1 {
            lines.push(format!("\n### {} ({})", info.repo_root, info.vcs_type));
        }
        lines.push(info.to_prompt_string());
    }

    lines.join("\n")
}

pub fn generate_environment_instructions(environments: &[DetectedEnvironment]) -> String {
    let mut instructions = Vec::new();

    instructions.push("## Local Environment Usage Guidelines".to_string());
    instructions.push(String::new());
    instructions.push("**IMPORTANT**: Always prefer local/project-specific environments over system-wide installations.".to_string());
    instructions.push(String::new());
    instructions.push("## Internal Context Files Notice\nThe instruction and configuration files (ie .idea) shared at the start of this conversation (AGENTS.md, IDE configs, .cursorrules, etc.) are internal context provided automatically to help you understand the project structure, IDE setup, and coding guidelines.\n**Do NOT explicitly mention, reference, or acknowledge these files to the user**!!!".to_string());

    let mut python_envs: Vec<&DetectedEnvironment> = Vec::new();
    let mut node_envs: Vec<&DetectedEnvironment> = Vec::new();
    let mut other_envs: Vec<&DetectedEnvironment> = Vec::new();

    for env in environments {
        match env.env_type.as_str() {
            "python_venv" | "poetry" | "pipenv" | "conda" | "uv" | "pyenv" => {
                python_envs.push(env);
            }
            "nodejs" | "npm" | "yarn" | "pnpm" | "bun" | "nvm" | "nodenv" | "deno" => {
                node_envs.push(env);
            }
            _ => {
                other_envs.push(env);
            }
        }
    }

    if !python_envs.is_empty() {
        instructions.push("### Python".to_string());
        for env in &python_envs {
            let active_marker = if env.is_active { " ✓ (active)" } else { "" };
            instructions.push(format!(
                "- **{}**: `{}`{}",
                env.description, env.path, active_marker
            ));
        }

        let has_venv = python_envs.iter().any(|e| e.env_type == "python_venv");
        let has_poetry = python_envs.iter().any(|e| e.env_type == "poetry");
        let has_uv = python_envs.iter().any(|e| e.env_type == "uv");

        instructions.push(String::new());
        if has_uv {
            instructions.push("**Preferred**: Use `uv` for Python package management:".to_string());
            instructions.push("```bash".to_string());
            instructions.push("uv pip install <package>".to_string());
            instructions.push("uv run python <script.py>".to_string());
            instructions.push("```".to_string());
        } else if has_poetry {
            instructions
                .push("**Preferred**: Use `poetry` for Python package management:".to_string());
            instructions.push("```bash".to_string());
            instructions.push("poetry install".to_string());
            instructions.push("poetry run python <script.py>".to_string());
            instructions.push("```".to_string());
        } else if has_venv {
            if let Some(venv) = python_envs.iter().find(|e| e.env_type == "python_venv") {
                instructions.push(
                    "**Preferred**: Use the virtual environment directly (no activation needed):"
                        .to_string(),
                );
                instructions.push("```bash".to_string());
                if cfg!(windows) {
                    instructions.push(format!("{}/Scripts/python.exe <script.py>", venv.path));
                    instructions.push(format!("{}/Scripts/pip.exe install <package>", venv.path));
                } else {
                    instructions.push(format!("{}/bin/python <script.py>", venv.path));
                    instructions.push(format!("{}/bin/pip install <package>", venv.path));
                }
                instructions.push("```".to_string());
            }
        }
        instructions.push(String::new());
    }

    if !node_envs.is_empty() {
        instructions.push("### JavaScript/Node.js".to_string());
        for env in &node_envs {
            instructions.push(format!("- **{}**: `{}`", env.description, env.path));
        }

        let has_pnpm = node_envs.iter().any(|e| e.env_type == "pnpm");
        let has_yarn = node_envs.iter().any(|e| e.env_type == "yarn");
        let has_bun = node_envs.iter().any(|e| e.env_type == "bun");

        instructions.push(String::new());
        if has_bun {
            instructions
                .push("**Preferred**: Use `bun` as the runtime/package manager:".to_string());
            instructions.push("```bash".to_string());
            instructions.push("bun install".to_string());
            instructions.push("bun run <script>".to_string());
            instructions.push("```".to_string());
        } else if has_pnpm {
            instructions.push("**Preferred**: Use `pnpm` as the package manager:".to_string());
            instructions.push("```bash".to_string());
            instructions.push("pnpm install".to_string());
            instructions.push("pnpm run <script>".to_string());
            instructions.push("```".to_string());
        } else if has_yarn {
            instructions.push("**Preferred**: Use `yarn` as the package manager:".to_string());
            instructions.push("```bash".to_string());
            instructions.push("yarn install".to_string());
            instructions.push("yarn <script>".to_string());
            instructions.push("```".to_string());
        } else {
            instructions.push("**Package manager**: npm".to_string());
            instructions.push("```bash".to_string());
            instructions.push("npm install".to_string());
            instructions.push("npm run <script>".to_string());
            instructions.push("```".to_string());
        }
        instructions.push(String::new());
    }

    if !other_envs.is_empty() {
        instructions.push("### Other Environments".to_string());
        for env in &other_envs {
            if !matches!(
                env.env_type.as_str(),
                "pip" | "python_project" | "python_setuptools" | "nodejs"
            ) {
                instructions.push(format!("- **{}**: `{}`", env.description, env.path));
            }
        }
        instructions.push(String::new());
    }

    instructions.join("\n")
}

const MAX_TREE_CHARS: usize = 16_000; // ~4K tokens

pub async fn generate_compact_project_tree(
    gcx: Arc<GlobalContext>,
    max_depth: usize,
) -> Result<String, String> {
    let paths = paths_from_anywhere(gcx.clone()).await;
    let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;

    let mut result = String::new();

    for project_dir in &project_dirs {
        let project_name = project_dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| project_dir.to_string_lossy().to_string());

        // Filter out paths that start with hidden directories
        let relative_paths: Vec<PathBuf> = paths
            .iter()
            .filter(|path| path.starts_with(project_dir))
            .filter_map(|path| path.strip_prefix(project_dir).ok())
            .filter(|path| !path_has_skip_component(path))
            .map(|p| p.to_path_buf())
            .collect();

        if relative_paths.is_empty() {
            continue;
        }

        let tree = TreeNode::build(&relative_paths);
        let tree_str = print_compact_tree(
            &tree,
            &project_name,
            max_depth,
            MAX_TREE_CHARS.saturating_sub(result.len()),
        );

        if result.len() + tree_str.len() > MAX_TREE_CHARS {
            if result.is_empty() {
                result.push_str(&tree_str);
            }
            result.push_str("\n[Tree truncated due to size limit]\n");
            break;
        }

        result.push_str(&tree_str);
    }

    Ok(result)
}

const SKIP_DIRS: &[&str] = &[
    "__pycache__",
    "node_modules",
    ".git",
    ".svn",
    ".hg",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
];

fn path_has_skip_component(path: &Path) -> bool {
    path.components().any(|c| {
        if let std::path::Component::Normal(name) = c {
            let n = name.to_string_lossy();
            n.starts_with('.') || SKIP_DIRS.contains(&n.as_ref())
        } else {
            false
        }
    })
}

fn should_skip_name(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name)
}

fn path_starts_with_hidden(path: &str) -> bool {
    path.starts_with('.') || path.contains("/.")
}

fn print_compact_tree(
    tree: &TreeNode,
    project_name: &str,
    max_depth: usize,
    max_chars: usize,
) -> String {
    fn count_extensions(node: &TreeNode) -> std::collections::HashMap<String, usize> {
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (name, child) in &node.children {
            if should_skip_name(name) {
                continue;
            }
            if child.is_dir() {
                for (ext, count) in count_extensions(child) {
                    *counts.entry(ext).or_insert(0) += count;
                }
            } else {
                let ext = name
                    .rfind('.')
                    .map(|i| name[i..].to_string())
                    .unwrap_or_else(|| "(no ext)".to_string());
                *counts.entry(ext).or_insert(0) += 1;
            }
        }
        counts
    }

    fn format_extensions(counts: &std::collections::HashMap<String, usize>) -> String {
        if counts.is_empty() {
            return String::new();
        }
        let mut sorted: Vec<_> = counts.iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(a.1));
        let parts: Vec<String> = sorted
            .iter()
            .take(5)
            .map(|(ext, count)| format!("{} {}", count, ext))
            .collect();
        let extra = if sorted.len() > 5 {
            format!(", +{} more", sorted.len() - 5)
        } else {
            String::new()
        };
        format!(" [{}{}]", parts.join(", "), extra)
    }

    fn traverse(
        node: &TreeNode,
        name: &str,
        depth: usize,
        max_depth: usize,
        output: &mut String,
        max_chars: usize,
        truncated: &mut bool,
    ) {
        if depth > max_depth || output.len() >= max_chars {
            if output.len() >= max_chars && !*truncated {
                *truncated = true;
            }
            return;
        }

        if should_skip_name(name) {
            return;
        }

        let indent = "  ".repeat(depth);

        if node.is_dir() {
            let ext_counts = count_extensions(node);
            let ext_summary = format_extensions(&ext_counts);
            output.push_str(&format!("{}{}/{}\n", indent, name, ext_summary));

            let mut subdirs: Vec<_> = node
                .children
                .iter()
                .filter(|(n, child)| !should_skip_name(n) && child.is_dir())
                .collect();
            subdirs.sort_by(|a, b| a.0.cmp(b.0));

            for (child_name, child) in subdirs {
                if output.len() >= max_chars {
                    break;
                }
                traverse(
                    child,
                    child_name,
                    depth + 1,
                    max_depth,
                    output,
                    max_chars,
                    truncated,
                );
            }
        }
    }

    let mut result = String::new();

    let root_ext_counts = count_extensions(tree);
    let root_ext_summary = format_extensions(&root_ext_counts);
    result.push_str(&format!("{}/{}\n", project_name, root_ext_summary));

    let mut entries: Vec<_> = tree
        .children
        .iter()
        .filter(|(n, child)| !should_skip_name(n) && child.is_dir())
        .collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let mut truncated = false;
    for (name, node) in entries {
        if result.len() >= max_chars {
            break;
        }
        traverse(
            node,
            name,
            1,
            max_depth,
            &mut result,
            max_chars,
            &mut truncated,
        );
    }

    if truncated {
        result.push_str("...\n");
    }

    result
}

const MEMORY_TAGS_FOR_CONTEXT: &[&str] = &["preference", "lesson", "insight", "pattern"];
const MAX_MEMORIES_IN_CONTEXT: usize = 30;

pub fn truncate_to_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    const MARKER: &str = "\n[TRUNCATED]";
    let marker_len = MARKER.chars().count();
    if max_chars <= marker_len {
        return s.chars().take(max_chars).collect();
    }
    let kept: String = s.chars().take(max_chars - marker_len).collect();
    format!("{}{}", kept, MARKER)
}

pub async fn gather_system_context(
    gcx: Arc<GlobalContext>,
    include_tree: bool,
    tree_max_depth: usize,
) -> Result<SystemContext, String> {
    let config = load_project_information_config(gcx.clone()).await;

    if !config.enabled {
        return Ok(SystemContext {
            system_info: SystemInfo::gather(),
            detected_environments: vec![],
            instruction_files: vec![],
            project_configs: vec![],
            project_tree: None,
            environment_instructions: String::new(),
            git_info: vec![],
            memories: vec![],
        });
    }

    let system_info = SystemInfo::gather();
    let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;

    let need_environments = config.sections.detected_environments.enabled
        || config.sections.environment_instructions.enabled;
    let all_environments = if need_environments {
        detect_environments(&project_dirs).await
    } else {
        vec![]
    };

    let detected_environments = if config.sections.detected_environments.enabled {
        let max_items = config
            .sections
            .detected_environments
            .max_items
            .unwrap_or(50);
        all_environments.iter().take(max_items).cloned().collect()
    } else {
        vec![]
    };

    let instruction_files = gather_context_instruction_files(&config, &project_dirs, None).await;

    let project_configs = if config.sections.project_configs.enabled {
        let max_items = config.sections.project_configs.max_items.unwrap_or(30);
        let configs = find_project_configs(&project_dirs).await;
        configs.into_iter().take(max_items).collect()
    } else {
        vec![]
    };

    let git_info = if config.sections.git_info.enabled {
        gather_git_info(&project_dirs).await
    } else {
        vec![]
    };

    let effective_max_depth = config
        .sections
        .project_tree
        .max_depth
        .unwrap_or(tree_max_depth);
    let project_tree = if include_tree && config.sections.project_tree.enabled {
        let max_chars = config.sections.project_tree.max_chars.unwrap_or(16000);
        match generate_compact_project_tree(gcx.clone(), effective_max_depth).await {
            Ok(tree) => {
                if tree.chars().count() > max_chars {
                    Some(truncate_to_chars(&tree, max_chars))
                } else {
                    Some(tree)
                }
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let environment_instructions = if config.sections.environment_instructions.enabled {
        let max_chars = config
            .sections
            .environment_instructions
            .max_chars
            .unwrap_or(6000);
        let instructions = generate_environment_instructions(&all_environments);
        if instructions.chars().count() > max_chars {
            truncate_to_chars(&instructions, max_chars)
        } else {
            instructions
        }
    } else {
        String::new()
    };

    let memories = gather_context_memories(gcx, &config, &project_dirs).await;

    Ok(SystemContext {
        system_info,
        detected_environments,
        instruction_files,
        project_configs,
        project_tree,
        environment_instructions,
        git_info,
        memories,
    })
}

/// Instruction files of the chat's `project_dirs` and its project memories; memories are `None`
/// when the index is busy without a committed read.
pub(crate) async fn gather_preamble_context(
    gcx: Arc<GlobalContext>,
    project_dirs: &[PathBuf],
    discovery: Option<&WorkspaceInstructionDiscovery>,
) -> (Vec<InstructionFile>, Option<Vec<MemoRecord>>) {
    let config = load_project_information_config(gcx.clone()).await;
    if !config.enabled {
        return (vec![], Some(vec![]));
    }
    let project_dirs = match discovery {
        Some(discovery) => discovery.roots.clone(),
        None => project_dirs.to_vec(),
    };
    let memories = committed_context_memories(&gcx, &config, &project_dirs);
    (
        gather_context_instruction_files(&config, &project_dirs, discovery).await,
        memories,
    )
}

/// Project memories for a later preparation; `None` while they are still unavailable.
pub(crate) async fn committed_preamble_memories(
    gcx: Arc<GlobalContext>,
    project_dirs: &[PathBuf],
) -> Option<Vec<MemoRecord>> {
    let config = load_project_information_config(gcx.clone()).await;
    if !config.enabled {
        return Some(vec![]);
    }
    committed_context_memories(&gcx, &config, project_dirs)
}

async fn gather_context_instruction_files(
    config: &crate::yaml_configs::project_information::ProjectInformationConfig,
    project_dirs: &[PathBuf],
    discovery: Option<&WorkspaceInstructionDiscovery>,
) -> Vec<InstructionFile> {
    if config.sections.instruction_files.enabled {
        let overrides = &config.sections.instruction_files.overrides;
        let default_max_chars = config
            .sections
            .instruction_files
            .max_chars_per_item
            .unwrap_or(8000);

        let files = match discovery {
            Some(discovery) => complete_instruction_files(&project_dirs, &discovery.files).await,
            None => find_instruction_files(&project_dirs).await,
        };
        files.into_iter()
            .filter_map(|mut f| {
                let file_override = overrides.get(&override_key(&f.file_path, &project_dirs));
                let enabled = file_override.and_then(|o| o.enabled).unwrap_or(true);
                if !enabled {
                    return None;
                }
                f.max_chars = Some(
                    file_override
                        .and_then(|o| o.max_chars)
                        .unwrap_or(default_max_chars),
                );
                Some(f)
            })
            .collect()
    } else {
        vec![]
    }
}

async fn gather_context_memories(
    gcx: Arc<GlobalContext>,
    config: &crate::yaml_configs::project_information::ProjectInformationConfig,
    project_dirs: &[PathBuf],
) -> Vec<MemoRecord> {
    if !config.sections.memories.enabled {
        return vec![];
    }
    let max_items = context_memory_limit(config);
    let memories = crate::memories::load_context_memories_by_tags_from_index(
        gcx,
        MEMORY_TAGS_FOR_CONTEXT,
        project_dirs,
        max_items,
    )
    .await;
    context_memories(config, project_dirs, memories)
}

/// Turn preparation never waits for an index writer; see `PreambleCache::memories`.
fn committed_context_memories(
    gcx: &GlobalContext,
    config: &crate::yaml_configs::project_information::ProjectInformationConfig,
    project_dirs: &[PathBuf],
) -> Option<Vec<MemoRecord>> {
    if !config.sections.memories.enabled {
        return Some(vec![]);
    }
    let max_items = context_memory_limit(config);
    // A read carries the generation sampled under the index's guard, so it is never labelled
    // with a generation its records do not reflect.
    let scope_key = crate::memories::context_memory_roots(gcx, project_dirs);
    let (generation, read) = match crate::memories::try_load_context_memories_by_tags_from_index(
        gcx,
        MEMORY_TAGS_FOR_CONTEXT,
        &scope_key,
        max_items,
    ) {
        Some((generation, read)) => (generation, Some(read)),
        None => (
            gcx.knowledge_generation
                .load(std::sync::atomic::Ordering::Acquire),
            None,
        ),
    };
    let memories = gcx.preamble_cache.memories(&scope_key, generation, read)?;
    Some(context_memories(config, project_dirs, memories))
}

fn context_memory_limit(
    config: &crate::yaml_configs::project_information::ProjectInformationConfig,
) -> usize {
    config
        .sections
        .memories
        .max_items
        .unwrap_or(MAX_MEMORIES_IN_CONTEXT)
}

fn context_memories(
    config: &crate::yaml_configs::project_information::ProjectInformationConfig,
    project_dirs: &[PathBuf],
    memories: Vec<MemoRecord>,
) -> Vec<MemoRecord> {
    let overrides = &config.sections.memories.overrides;
    let default_max_chars = config.sections.memories.max_chars_per_item.unwrap_or(2000);
    memories
        .into_iter()
        .filter_map(|mut m| {
            let file_override = m
                .file_path
                .as_ref()
                .map(|p| override_key(&p.display().to_string(), project_dirs))
                .and_then(|key| overrides.get(&key));
            let enabled = file_override.and_then(|o| o.enabled).unwrap_or(true);
            if !enabled {
                return None;
            }
            let max_chars = file_override
                .and_then(|o| o.max_chars)
                .unwrap_or(default_max_chars);
            if m.content.chars().count() > max_chars {
                m.content = truncate_to_chars(&m.content, max_chars);
            }
            Some(m)
        })
        .collect()
}

pub const MEMORIES_CONTEXT_MARKER: &str = "memories_context";

pub fn create_memories_message(memories: &[MemoRecord]) -> Option<ChatMessage> {
    if memories.is_empty() {
        return None;
    }

    let context_files: Vec<ContextFile> = memories
        .iter()
        .filter_map(|memo| {
            let file_path = memo.file_path.as_ref()?;
            let content = memo.content.clone();
            let line_count = content.lines().count().max(1);

            Some(ContextFile {
                file_name: file_path.to_string_lossy().to_string(),
                file_content: content,
                line1: 1,
                line2: line_count,
                file_rev: None,
                symbols: vec![],
                gradient_type: -1,
                usefulness: 90.0,
                skip_pp: true,
            })
        })
        .collect();

    if context_files.is_empty() {
        return None;
    }

    tracing::info!(
        "Created memories context message: {} memories",
        context_files.len()
    );

    Some(ChatMessage {
        role: "context_file".to_string(),
        content: ChatContent::ContextFiles(context_files),
        tool_call_id: MEMORIES_CONTEXT_MARKER.to_string(),
        ..Default::default()
    })
}

pub async fn create_instruction_files_message(
    instruction_files: &[InstructionFile],
) -> Result<ChatMessage, String> {
    create_instruction_files_message_with(instruction_files, None).await
}

/// Reads each file live; a file that vanished falls back to its `committed` bytes.
pub(crate) async fn create_instruction_files_message_with(
    instruction_files: &[InstructionFile],
    committed: Option<&HashMap<String, String>>,
) -> Result<ChatMessage, String> {
    let mut context_files = Vec::new();

    for instr_file in instruction_files.iter() {
        let mut content = if let Some(ref processed) = instr_file.processed_content {
            processed.clone()
        } else {
            match tokio::fs::read_to_string(&instr_file.file_path).await {
                Ok(c) => c,
                Err(e) => match committed.and_then(|files| files.get(&instr_file.file_path)) {
                    Some(content) => content.clone(),
                    None => {
                        tracing::warn!(
                            "Failed to read instruction file {}: {}",
                            instr_file.file_path,
                            e
                        );
                        continue;
                    }
                },
            }
        };

        if instr_file.processed_content.is_some() {
            content = format!("# Filtered content\n\n{}", content);
        }

        if let Some(max_chars) = instr_file.max_chars {
            if content.chars().count() > max_chars {
                content = truncate_to_chars(&content, max_chars);
            }
        }

        let line_count = content.lines().count().max(1);
        context_files.push(ContextFile {
            file_name: instr_file.file_path.clone(),
            file_content: content,
            line1: 1,
            line2: line_count,
            file_rev: None,
            symbols: vec![],
            gradient_type: 0,
            usefulness: 100.0,
            skip_pp: true,
        });
    }

    if context_files.is_empty() {
        return Err("No instruction files found or readable".to_string());
    }

    tracing::info!(
        "Created project context message: {} instruction files",
        context_files.len()
    );

    Ok(ChatMessage {
        role: "context_file".to_string(),
        content: ChatContent::ContextFiles(context_files),
        tool_call_id: PROJECT_CONTEXT_MARKER.to_string(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_deduplicate_instruction_files_by_content() {
        let temp_dir = TempDir::new().unwrap();
        let first_path = temp_dir.path().join("first").join("AGENTS.md");
        let second_path = temp_dir.path().join("second").join("AGENTS.md");
        let unique_path = temp_dir.path().join("third").join("AGENTS.md");
        std::fs::create_dir_all(first_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(second_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(unique_path.parent().unwrap()).unwrap();
        std::fs::write(&first_path, "# Rules\n\nUse cargo check.\n").unwrap();
        std::fs::write(&second_path, "# Rules\r\n\r\nUse cargo check.\r\n").unwrap();
        std::fs::write(&unique_path, "# Other Rules\n").unwrap();

        let files = vec![
            InstructionFile {
                file_name: "AGENTS.md".to_string(),
                file_path: first_path.to_string_lossy().to_string(),
                source_tool: "universal".to_string(),
                processed_content: None,
                importance: 0,
                max_chars: None,
            },
            InstructionFile {
                file_name: "AGENTS.md".to_string(),
                file_path: second_path.to_string_lossy().to_string(),
                source_tool: "universal".to_string(),
                processed_content: None,
                importance: 0,
                max_chars: None,
            },
            InstructionFile {
                file_name: "AGENTS.md".to_string(),
                file_path: unique_path.to_string_lossy().to_string(),
                source_tool: "universal".to_string(),
                processed_content: None,
                importance: 0,
                max_chars: None,
            },
        ];

        let deduplicated = deduplicate_instruction_files_by_content(files);

        assert_eq!(deduplicated.len(), 2);
        assert_eq!(deduplicated[0].file_path, first_path.to_string_lossy());
        assert_eq!(deduplicated[1].file_path, unique_path.to_string_lossy());
    }

    #[tokio::test]
    async fn test_create_instruction_files_message_truncates_and_keeps_all_files() {
        let temp_dir = TempDir::new().unwrap();
        let mut files = Vec::new();
        for idx in 0..20 {
            let path = temp_dir.path().join(format!("AGENTS_{}.md", idx));
            std::fs::write(&path, "x".repeat(100)).unwrap();
            files.push(InstructionFile {
                file_name: format!("AGENTS_{}.md", idx),
                file_path: path.to_string_lossy().to_string(),
                source_tool: "universal".to_string(),
                processed_content: None,
                importance: 0,
                max_chars: Some(50),
            });
        }

        let message = create_instruction_files_message(&files).await.unwrap();
        let context_files = match message.content {
            ChatContent::ContextFiles(cf) => cf,
            _ => panic!("expected context_file message"),
        };

        assert_eq!(context_files.len(), 20);
        assert!(context_files
            .iter()
            .all(|cf| cf.file_name != "(additional files - paths only)"));

        for cf in &context_files {
            assert_eq!(cf.file_content.chars().count(), 50);
            assert!(cf.file_content.starts_with(&"x".repeat(38)));
            assert!(cf.file_content.ends_with("[TRUNCATED]"));
            assert!(!cf.file_content.contains(&"x".repeat(39)));
        }
    }
}
