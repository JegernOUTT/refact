use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::files_correction::get_project_dirs;
use crate::global_context::GlobalContext;
use crate::yaml_configs::customization_types::*;
use crate::yaml_configs::project_configs_bootstrap::{
    global_configs_try_create_all, compute_checksum, get_default_checksum,
};

pub use refact_yaml_configs::registry_cache::{RegistryCache, RegistryCacheManager};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigScope {
    Global,
    Local,
}

pub async fn load_registry_from_dir(dir: &Path) -> ProjectRegistry {
    let mut registry = ProjectRegistry::default();

    load_modes(&dir.join("modes"), &mut registry, false).await;
    load_subagents(&dir.join("subagents"), &mut registry, false).await;
    load_toolbox_commands(&dir.join("toolbox_commands"), &mut registry).await;
    load_code_lens(&dir.join("code_lens"), &mut registry).await;

    registry
}

const BUILTIN_SUBAGENT_TOOL_IDS: &[&str] = &[
    "subagent",
    "agent_list",
    "agent_status",
    "wait",
    "agent_result",
    "agent_cancel",
];

pub fn is_builtin_subagent_tool_id(id: &str) -> bool {
    BUILTIN_SUBAGENT_TOOL_IDS.contains(&id)
}

pub fn should_expose_subagent_as_config_tool(config: &SubagentConfig) -> bool {
    config.expose_as_tool && !config.has_code && !is_builtin_subagent_tool_id(&config.id)
}

/// The effective registry: global and project files, where a shipped default whose global file
/// is missing comes from its embedded copy (as the fresh-chat modes do); nothing is written.
pub async fn load_merged_registry(global_dir: &Path, local_dir: Option<&Path>) -> ProjectRegistry {
    let mut global_registry = load_registry_from_dir(global_dir).await;
    add_missing_shipped_defaults(global_dir, &mut global_registry).await;

    let local_registry = match local_dir {
        Some(dir) => {
            let refact_dir = dir.join(".refact");
            load_local_registry_skip_defaults(&refact_dir).await
        }
        None => ProjectRegistry::default(),
    };

    merge_registries(global_registry, local_registry)
}

async fn load_local_registry_skip_defaults(refact_dir: &Path) -> ProjectRegistry {
    let mut registry = ProjectRegistry::default();

    load_modes_skip_defaults(&refact_dir.join("modes"), &mut registry).await;
    load_subagents_skip_defaults(&refact_dir.join("subagents"), &mut registry).await;
    load_toolbox_commands_skip_defaults(&refact_dir.join("toolbox_commands"), &mut registry).await;
    load_code_lens_skip_defaults(&refact_dir.join("code_lens"), &mut registry).await;

    registry
}

fn merge_registries(global: ProjectRegistry, local: ProjectRegistry) -> ProjectRegistry {
    let mut merged = global;

    for (id, config) in local.modes {
        merged.modes.insert(id, config);
    }

    let mut all_overrides = local.mode_overrides;
    all_overrides.extend(merged.mode_overrides);
    merged.mode_overrides = all_overrides;

    for (id, config) in local.subagents {
        merged.subagents.insert(id, config);
    }

    let mut all_subagent_overrides = local.subagent_overrides;
    all_subagent_overrides.extend(merged.subagent_overrides);
    merged.subagent_overrides = all_subagent_overrides;

    for (id, config) in local.toolbox_commands {
        merged.toolbox_commands.insert(id, config);
    }

    for (id, config) in local.code_lens {
        merged.code_lens.insert(id, config);
    }

    merged.errors.extend(local.errors);

    merged
}

async fn load_modes(dir: &Path, registry: &mut ProjectRegistry, skip_defaults: bool) {
    let paths = collect_yaml_paths(dir).await;

    for path in paths {
        if skip_defaults && is_unchanged_default(&path, "modes").await {
            continue;
        }
        match load_yaml_file::<ModeConfig>(&path).await {
            Ok(config) => insert_mode(registry, &path, config),
            Err(e) => {
                registry.errors.push(RegistryError {
                    file_path: path.display().to_string(),
                    error: e,
                });
            }
        }
    }
}

fn insert_mode(registry: &mut ProjectRegistry, path: &Path, config: ModeConfig) {
    if config.base.is_some() && config.match_models.is_some() {
        registry.mode_overrides.push(config);
    } else if registry.modes.contains_key(&config.id) {
        registry.errors.push(RegistryError {
            file_path: path.display().to_string(),
            error: format!("duplicate mode id '{}'", config.id),
        });
    } else {
        registry.modes.insert(config.id.clone(), config);
    }
}

async fn load_modes_skip_defaults(dir: &Path, registry: &mut ProjectRegistry) {
    load_modes(dir, registry, true).await;
}

async fn load_subagents(dir: &Path, registry: &mut ProjectRegistry, skip_defaults: bool) {
    let paths = collect_yaml_paths(dir).await;

    for path in paths {
        if skip_defaults && is_unchanged_default(&path, "subagents").await {
            continue;
        }
        match load_yaml_file::<SubagentConfig>(&path).await {
            Ok(config) => {
                if config.base.is_some() && config.match_models.is_some() {
                    registry.subagent_overrides.push(config);
                } else if registry.subagents.contains_key(&config.id) {
                    registry.errors.push(RegistryError {
                        file_path: path.display().to_string(),
                        error: format!("duplicate subagent id '{}'", config.id),
                    });
                } else {
                    registry.subagents.insert(config.id.clone(), config);
                }
            }
            Err(e) => {
                registry.errors.push(RegistryError {
                    file_path: path.display().to_string(),
                    error: e,
                });
            }
        }
    }
}

async fn load_subagents_skip_defaults(dir: &Path, registry: &mut ProjectRegistry) {
    load_subagents(dir, registry, true).await;
}

async fn load_toolbox_commands(dir: &Path, registry: &mut ProjectRegistry) {
    load_toolbox_commands_inner(dir, registry, false).await;
}

async fn load_toolbox_commands_skip_defaults(dir: &Path, registry: &mut ProjectRegistry) {
    load_toolbox_commands_inner(dir, registry, true).await;
}

async fn load_toolbox_commands_inner(
    dir: &Path,
    registry: &mut ProjectRegistry,
    skip_defaults: bool,
) {
    let paths = collect_yaml_paths(dir).await;

    for path in paths {
        if skip_defaults && is_unchanged_default(&path, "toolbox_commands").await {
            continue;
        }
        match load_yaml_file::<ToolboxCommandConfig>(&path).await {
            Ok(config) => {
                if registry.toolbox_commands.contains_key(&config.id) {
                    registry.errors.push(RegistryError {
                        file_path: path.display().to_string(),
                        error: format!("duplicate toolbox_command id '{}'", config.id),
                    });
                } else {
                    registry.toolbox_commands.insert(config.id.clone(), config);
                }
            }
            Err(e) => {
                registry.errors.push(RegistryError {
                    file_path: path.display().to_string(),
                    error: e,
                });
            }
        }
    }
}

async fn load_code_lens(dir: &Path, registry: &mut ProjectRegistry) {
    load_code_lens_inner(dir, registry, false).await;
}

async fn load_code_lens_skip_defaults(dir: &Path, registry: &mut ProjectRegistry) {
    load_code_lens_inner(dir, registry, true).await;
}

async fn load_code_lens_inner(dir: &Path, registry: &mut ProjectRegistry, skip_defaults: bool) {
    let paths = collect_yaml_paths(dir).await;

    for path in paths {
        if skip_defaults && is_unchanged_default(&path, "code_lens").await {
            continue;
        }
        match load_yaml_file::<CodeLensConfig>(&path).await {
            Ok(config) => {
                if registry.code_lens.contains_key(&config.id) {
                    registry.errors.push(RegistryError {
                        file_path: path.display().to_string(),
                        error: format!("duplicate code_lens id '{}'", config.id),
                    });
                } else {
                    registry.code_lens.insert(config.id.clone(), config);
                }
            }
            Err(e) => {
                registry.errors.push(RegistryError {
                    file_path: path.display().to_string(),
                    error: e,
                });
            }
        }
    }
}

async fn collect_yaml_paths(dir: &Path) -> Vec<PathBuf> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(e) => e,
        Err(_) => return vec![],
    };

    let mut paths = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path
            .extension()
            .map(|e| e == "yaml" || e == "yml")
            .unwrap_or(false)
        {
            let effectively_empty = tokio::fs::read_to_string(&path)
                .await
                .map(|c| c.trim().is_empty())
                .unwrap_or(false);
            if !effectively_empty {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths
}

async fn load_yaml_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let content = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("Failed to read file: {}", e))?;
    serde_yaml::from_str(&content).map_err(|e| format!("Failed to parse YAML: {}", e))
}

async fn is_unchanged_default(path: &Path, kind: &str) -> bool {
    let filename = match path.file_name().and_then(|f| f.to_str()) {
        Some(f) => f,
        None => return false,
    };

    let default_checksum = match get_default_checksum(kind, filename) {
        Some(c) => c,
        None => return false,
    };

    let content = match tokio::fs::read_to_string(path).await {
        Ok(c) => c,
        Err(_) => return false,
    };

    compute_checksum(&content) == default_checksum
}

fn select_mode_override<'a>(
    registry: &'a ProjectRegistry,
    mode_id: &str,
    model_id: &str,
) -> Option<&'a ModeConfig> {
    registry
        .mode_overrides
        .iter()
        .filter(|o| o.base.as_deref() == Some(mode_id))
        .filter_map(|o| {
            o.match_models
                .as_ref()
                .and_then(|patterns| best_matching_pattern_specificity(model_id, patterns))
                .map(|specificity| (specificity, o))
        })
        .fold(None, best_override_by_specificity)
        .map(|(_, o)| o)
}

pub fn mode_override_tool_drift(
    registry: &ProjectRegistry,
    mode_id: &str,
    model_id: Option<&str>,
) -> Option<(String, Vec<String>)> {
    let base = registry.modes.get(mode_id)?;
    let overlay = select_mode_override(registry, mode_id, model_id?)?;
    let override_config = overlay.override_config.as_ref()?;
    override_config.tools_replace.as_ref()?;

    let resolved = base.apply_override(override_config);
    let dropped =
        crate::yaml_configs::mode_validation::dropped_tool_names(&base.tools, &resolved.tools);
    if dropped.is_empty() {
        None
    } else {
        Some((overlay.id.clone(), dropped))
    }
}

pub fn resolve_mode_for_model(
    registry: &ProjectRegistry,
    mode_id: &str,
    model_id: Option<&str>,
) -> Option<ModeConfig> {
    let base = registry.modes.get(mode_id)?;

    let model_id = match model_id {
        Some(m) => m,
        None => return Some(base.clone()),
    };

    let matching_override = select_mode_override(registry, mode_id, model_id);

    match matching_override {
        Some(override_config) => {
            if let Some(ref ov) = override_config.override_config {
                Some(base.apply_override(ov))
            } else {
                Some(base.clone())
            }
        }
        None => Some(base.clone()),
    }
}

pub fn resolve_subagent_for_model(
    registry: &ProjectRegistry,
    subagent_id: &str,
    model_id: Option<&str>,
) -> Option<SubagentConfig> {
    let base = registry.subagents.get(subagent_id)?;

    let model_id = match model_id {
        Some(m) => m,
        None => return Some(base.clone()),
    };

    let matching_override = registry
        .subagent_overrides
        .iter()
        .filter(|o| o.base.as_deref() == Some(subagent_id))
        .filter_map(|o| {
            o.match_models
                .as_ref()
                .and_then(|patterns| best_matching_pattern_specificity(model_id, patterns))
                .map(|specificity| (specificity, o))
        })
        .fold(None, best_override_by_specificity)
        .map(|(_, o)| o);

    match matching_override {
        Some(override_config) => Some(base.apply_override(override_config)),
        None => Some(base.clone()),
    }
}

fn model_matches_pattern(model_id: &str, pattern: &str) -> bool {
    let canonical = crate::caps::model_caps::canonicalize_model_name(model_id);
    let candidates = [
        canonical.original.as_str(),
        canonical.provider_stripped.as_str(),
        canonical.base_model.as_str(),
        canonical.last_segment.as_str(),
        canonical.last_segment_base.as_str(),
    ];

    candidates
        .iter()
        .any(|c| model_matches_pattern_single(c, pattern))
        || {
            let pattern_norm = normalize_model_match_str(pattern);
            candidates
                .iter()
                .any(|c| model_matches_pattern_single(&normalize_model_match_str(c), &pattern_norm))
        }
}

fn normalize_model_match_str(s: &str) -> String {
    s.to_lowercase().replace('.', "-")
}

fn model_matches_pattern_single(model_id: &str, pattern: &str) -> bool {
    if !pattern.contains('*') {
        return model_id == pattern;
    }

    let segments: Vec<_> = pattern
        .split('*')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        return true;
    }

    let mut remaining = model_id;
    for (index, segment) in segments.iter().enumerate() {
        if index == 0 && !pattern.starts_with('*') {
            if !remaining.starts_with(segment) {
                return false;
            }
            remaining = &remaining[segment.len()..];
        } else if index == segments.len() - 1 && !pattern.ends_with('*') {
            return remaining.ends_with(segment);
        } else if let Some(segment_pos) = remaining.find(segment) {
            remaining = &remaining[segment_pos + segment.len()..];
        } else {
            return false;
        }
    }

    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModelPatternSpecificity {
    exact: bool,
    wildcard_rank: u8,
    literal_chars: usize,
}

impl ModelPatternSpecificity {
    fn for_pattern(pattern: &str) -> Self {
        let exact = !pattern.contains('*');
        Self {
            exact,
            wildcard_rank: if exact {
                0
            } else {
                wildcard_specificity_rank(pattern)
            },
            literal_chars: pattern.chars().filter(|c| *c != '*').count(),
        }
    }

    fn is_more_specific_than(self, other: Self) -> bool {
        if self.exact && other.exact {
            false
        } else if self.exact != other.exact {
            self.exact
        } else if self.wildcard_rank != other.wildcard_rank {
            self.wildcard_rank > other.wildcard_rank
        } else {
            self.literal_chars > other.literal_chars
        }
    }
}

fn wildcard_specificity_rank(pattern: &str) -> u8 {
    if is_specific_wildcard(pattern) {
        3
    } else if is_contains_wildcard(pattern) {
        2
    } else {
        1
    }
}

fn is_specific_wildcard(pattern: &str) -> bool {
    let literal = pattern.replace('*', "");
    literal
        .chars()
        .any(|c| c.is_ascii_digit() || c == '.' || c == '/' || c == '_')
}

fn is_contains_wildcard(pattern: &str) -> bool {
    pattern.starts_with('*') && pattern.ends_with('*') && pattern.chars().any(|c| c != '*')
}

fn best_matching_pattern_specificity(
    model_id: &str,
    patterns: &[String],
) -> Option<ModelPatternSpecificity> {
    patterns
        .iter()
        .filter(|pattern| model_matches_pattern(model_id, pattern))
        .map(|pattern| ModelPatternSpecificity::for_pattern(pattern))
        .fold(None, |best, specificity| match best {
            Some(best) if !specificity.is_more_specific_than(best) => Some(best),
            _ => Some(specificity),
        })
}

fn best_override_by_specificity<'a, T>(
    best: Option<(ModelPatternSpecificity, &'a T)>,
    candidate: (ModelPatternSpecificity, &'a T),
) -> Option<(ModelPatternSpecificity, &'a T)> {
    match best {
        Some(best) if !candidate.0.is_more_specific_than(best.0) => Some(best),
        _ => Some(candidate),
    }
}

pub fn match_tool_confirm_action(rules: &[ToolConfirmRule], tool_name: &str) -> Option<String> {
    for rule in rules {
        if glob_matches(&rule.match_pattern, tool_name) {
            return Some(rule.action.clone());
        }
    }
    None
}

fn glob_matches(pattern: &str, name: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if pattern.ends_with("*") {
        let prefix = &pattern[..pattern.len() - 1];
        return name.starts_with(prefix);
    }
    if pattern.starts_with("*") {
        let suffix = &pattern[1..];
        return name.ends_with(suffix);
    }
    pattern == name
}

pub(crate) fn customization_generation(gcx: &GlobalContext) -> u64 {
    let _cache = gcx
        .project_registry_cache
        .read()
        .unwrap_or_else(|e| e.into_inner());
    gcx.tool_catalog_generations
        .customization
        .load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn committed_registry(
    gcx: &GlobalContext,
    modes: &crate::client_state::refresh::FreshChatModes,
) -> Option<ProjectRegistry> {
    let scope = modes.effective_project_root.as_ref().unwrap_or(&gcx.config_dir);
    let cache = gcx.project_registry_cache.read().ok()?;
    let mut registry = cache.cache.get(scope).map(|entry| entry.registry.clone()).unwrap_or_default();
    registry.modes.clone_from(&modes.registry.modes);
    registry.mode_overrides.clone_from(&modes.registry.mode_overrides);
    Some(registry)
}

tokio::task_local! {
    pub(crate) static COMMITTED_ANCILLARY: (Arc<GlobalContext>, ProjectRegistry);
}

pub async fn get_project_registry(gcx: Arc<GlobalContext>) -> Option<ProjectRegistry> {
    if let Ok(Some(registry)) = COMMITTED_ANCILLARY.try_with(|(owner, registry)| {
        Arc::ptr_eq(owner, &gcx).then(|| registry.clone())
    }) {
        return Some(registry);
    }
    if let Some(modes) = committed_modes_in_scope(&gcx) {
        return committed_registry(&gcx, &modes);
    }
    let dirs = get_project_dirs(gcx.clone()).await;
    get_project_registry_for_root(gcx, dirs.first().cloned(), false)
        .await
        .ok()
}

fn read_modes_dir(
    modes: &Path,
) -> std::io::Result<std::collections::BTreeMap<String, std::io::Result<String>>> {
    let resolved = match dunce::canonicalize(modes) {
        Ok(resolved) => resolved,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Default::default());
        }
        Err(error) => return Err(error),
    };
    let (Some(parent), Some(name)) = (
        resolved.parent(),
        resolved.file_name().and_then(|name| name.to_str()),
    ) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{}: unsupported modes directory", resolved.display()),
        ));
    };
    match crate::files_in_workspace::read_config_yaml_dir(parent, name, |_| true) {
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(Default::default()),
        result => result.map_err(|error| {
            std::io::Error::new(error.kind(), format!("{}: {error}", modes.display()))
        }),
    }
}

pub(crate) fn shipped_modes() -> Arc<ProjectRegistry> {
    static SHIPPED: std::sync::OnceLock<Arc<ProjectRegistry>> = std::sync::OnceLock::new();
    SHIPPED.get_or_init(|| {
        let mut registry = ProjectRegistry::default();
        for (filename, content) in crate::yaml_configs::project_configs_bootstrap::embedded_defaults("modes") {
            let config = serde_yaml::from_str(&content)
                .unwrap_or_else(|error| panic!("invalid shipped mode {filename}: {error}"));
            insert_mode(&mut registry, Path::new(&filename), config);
        }
        Arc::new(registry)
    }).clone()
}

pub(crate) async fn load_unscoped_modes(
    gcx: &Arc<GlobalContext>,
    raw_folders: &[PathBuf],
) -> std::io::Result<(ProjectRegistry, Option<PathBuf>)> {
    let project_root = crate::files_correction::project_dirs_for_unscoped_paths(
        gcx.cache_dir.as_path(),
        raw_folders,
    )
    .into_iter()
    .next();
    let config_dir = gcx.config_dir.clone();
    tokio::task::spawn_blocking(move || {
        let mut global = read_modes_dir(&config_dir.join("modes"))?;
        for (filename, content) in crate::yaml_configs::project_configs_bootstrap::embedded_defaults("modes") {
            global.entry(filename).or_insert(Ok(content));
        }
        let parse = |files: std::collections::BTreeMap<String, std::io::Result<String>>, local| {
            let mut registry = ProjectRegistry::default();
            for (filename, content) in files {
                let Ok(content) = content else { continue; };
                if local && get_default_checksum("modes", &filename).is_some_and(|checksum| checksum == compute_checksum(&content)) {
                    continue;
                }
                if let Ok(config) = serde_yaml::from_str(&content) {
                    insert_mode(&mut registry, Path::new(&filename), config);
                }
            }
            registry
        };
        let local = match project_root.as_ref() {
            Some(root) => parse(read_modes_dir(&root.join(".refact").join("modes"))?, true),
            None => ProjectRegistry::default(),
        };
        Ok((merge_registries(parse(global, false), local), project_root))
    }).await.map_err(std::io::Error::other)?
}

async fn add_missing_shipped_defaults(config_dir: &Path, global: &mut ProjectRegistry) {
    use crate::yaml_configs::project_configs_bootstrap::embedded_defaults;
    let mut missing = Vec::new();
    for kind in ["modes", "subagents", "toolbox_commands", "code_lens"] {
        for (filename, content) in embedded_defaults(kind) {
            let path = config_dir.join(kind).join(&filename);
            if !tokio::fs::try_exists(&path).await.unwrap_or(true) {
                missing.push((kind, filename, content));
            }
        }
    }
    for (kind, filename, content) in missing {
        let path = Path::new(&filename);
        match kind {
            "modes" => {
                if let Ok(config) = serde_yaml::from_str::<ModeConfig>(&content) {
                    let overlay = config.base.is_some() && config.match_models.is_some();
                    if overlay || !global.modes.contains_key(&config.id) {
                        insert_mode(global, path, config);
                    }
                }
            }
            "subagents" => {
                if let Ok(config) = serde_yaml::from_str::<SubagentConfig>(&content) {
                    if config.base.is_some() && config.match_models.is_some() {
                        global.subagent_overrides.push(config);
                    } else if !global.subagents.contains_key(&config.id) {
                        global.subagents.insert(config.id.clone(), config);
                    }
                }
            }
            "toolbox_commands" => {
                if let Ok(config) = serde_yaml::from_str::<ToolboxCommandConfig>(&content) {
                    global
                        .toolbox_commands
                        .entry(config.id.clone())
                        .or_insert(config);
                }
            }
            _ => {
                if let Ok(config) = serde_yaml::from_str::<CodeLensConfig>(&content) {
                    global.code_lens.entry(config.id.clone()).or_insert(config);
                }
            }
        }
    }
}

/// One disk load per cache miss: an invalidation during the load leaves its result
/// unpublished instead of loading again. Shipped defaults are installed at startup, not here.
pub async fn get_project_registry_for_root(
    gcx: Arc<GlobalContext>,
    project_root: Option<PathBuf>,
    validate: bool,
) -> Result<ProjectRegistry, String> {
    let config_dir = gcx.config_dir.clone();
    let cache_key = project_root.clone().unwrap_or_else(|| config_dir.clone());
    let generation = {
        let cache = gcx
            .project_registry_cache
            .read()
            .map_err(|_| "customization cache unavailable")?;
        if let Some(cached) = cache.get(&cache_key) {
            if validate && !cached.registry.errors.is_empty() {
                return Err("customization registry reload has validation errors".into());
            }
            return Ok(cached.registry.clone());
        }
        gcx.tool_catalog_generations
            .customization
            .load(std::sync::atomic::Ordering::Acquire)
    };
    #[cfg(test)]
    gcx.client_state_refresh.record_legacy_modes_load();
    #[cfg(any(test, feature = "test-support"))]
    if crate::test_mode::active() {
        load_gates::pass_registry_load_gate(&gcx, &cache_key).await;
    }
    let loaded = load_merged_registry(&config_dir, project_root.as_deref()).await;
    #[cfg(test)]
    tests::before_registry_publication(&gcx, &cache_key, &loaded);
    let mut cache = gcx
        .project_registry_cache
        .write()
        .map_err(|_| "customization cache unavailable")?;
    let current = gcx
        .tool_catalog_generations
        .customization
        .load(std::sync::atomic::Ordering::Acquire)
        == generation;
    let registry = match cache.get(&cache_key) {
        Some(cached) => cached.registry.clone(),
        None => loaded,
    };
    if validate && !registry.errors.is_empty() {
        return Err("customization registry reload has validation errors".into());
    }
    if current && cache.get(&cache_key).is_none() {
        cache.insert(cache_key, registry.clone());
    }
    Ok(registry)
}

#[allow(dead_code)]
pub async fn get_global_registry(gcx: Arc<GlobalContext>) -> ProjectRegistry {
    let config_dir = gcx.config_dir.clone();
    let _ = global_configs_try_create_all(&config_dir).await;
    load_registry_from_dir(&config_dir).await
}

pub async fn invalidate_all_registry_caches(gcx: Arc<GlobalContext>) {
    invalidate_customization_caches(&gcx, true);
}

pub fn invalidate_customization_caches(gcx: &GlobalContext, modes_changed: bool) {
    let mut cache = gcx
        .project_registry_cache
        .write()
        .unwrap_or_else(|e| e.into_inner());
    cache.cache.clear();
    gcx.tool_catalog_generations.advance_customization();
    if modes_changed {
        gcx.client_state_refresh.modes_changed();
    }
    crate::event_bus_core::metadata::changed(gcx);
}

tokio::task_local! {
    static COMMITTED_MODES: (Arc<GlobalContext>, Arc<crate::client_state::refresh::FreshChatModes>);
}

pub(crate) async fn with_committed_modes<F: std::future::Future>(
    gcx: &Arc<GlobalContext>,
    modes: Option<Arc<crate::client_state::refresh::FreshChatModes>>,
    future: F,
) -> F::Output {
    if let Some(modes) = modes {
        COMMITTED_MODES.scope((gcx.clone(), modes), future).await
    } else {
        future.await
    }
}

pub(crate) fn committed_modes_in_scope(
    gcx: &Arc<GlobalContext>,
) -> Option<Arc<crate::client_state::refresh::FreshChatModes>> {
    COMMITTED_MODES.try_with(|(owner, modes)| Arc::ptr_eq(owner, gcx).then(|| modes.clone()))
        .ok().flatten()
        .or_else(|| crate::chat::provider_committed_modes(gcx))
}

pub async fn get_mode_config(
    gcx: Arc<GlobalContext>,
    mode_id: &str,
    model_id: Option<&str>,
) -> Option<ModeConfig> {
    let registry = match committed_modes_in_scope(&gcx) {
        Some(modes) => modes.registry.clone(),
        None => Arc::new(get_project_registry(gcx.clone()).await?),
    };
    if let Some((overlay_id, dropped)) = mode_override_tool_drift(&registry, mode_id, model_id) {
        crate::yaml_configs::mode_validation::warn_override_tool_drift(
            gcx,
            mode_id,
            &overlay_id,
            &dropped,
        )
        .await;
    }
    resolve_mode_for_model(&registry, mode_id, model_id)
}

pub async fn get_subagent_config(
    gcx: Arc<GlobalContext>,
    subagent_id: &str,
    model_id: Option<&str>,
) -> Option<SubagentConfig> {
    let registry = get_project_registry(gcx).await?;
    resolve_subagent_for_model(&registry, subagent_id, model_id)
}

/// Decode historical aliases without converting an unresolved ID into Agent.
/// Unknown IDs stay on the compatibility path; a missing catalog entry grants no tools.
pub fn map_legacy_mode_to_id(mode: &str) -> &str {
    let mode = mode.trim();
    match mode.to_ascii_lowercase().as_str() {
        "no_tools" | "explore" => "explore",
        "agent" => "agent",
        "configure" | "configurator" => "configurator",
        "task_planner" => "task_planner",
        "task_agent" => "task_agent",
        "brainstorm" | "brainstorming" => "brainstorming",
        "ask" => "ask",
        "plan" => "plan",
        "solo" => "solo",
        "review" => "review",
        "buddy" => "buddy",
        _ => mode,
    }
}

/// Publish fixture policy before exercising paths that never wait for a cold registry.
#[cfg(any(test, feature = "test-support"))]
pub async fn commit_project_registry(gcx: &Arc<GlobalContext>, root: &Path) {
    use crate::yaml_configs::mode_scope::{committed_registry, ModeScope};
    get_project_registry_for_root(gcx.clone(), Some(root.to_path_buf()), false)
        .await
        .expect("load fixture project registry");
    let scope = ModeScope::Project(root.to_path_buf());
    assert!(
        committed_registry(gcx, &scope).await.is_some(),
        "fixture registry was not committed for {scope:?}"
    );
}

/// Test hooks that hold registry loads; tests in crates above core use them too.
#[cfg(any(test, feature = "test-support"))]
pub mod load_gates {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use crate::global_context::GlobalContext;

    type LoadGates = std::sync::Mutex<HashMap<(PathBuf, PathBuf), Arc<tokio::sync::Semaphore>>>;
    static LOAD_GATES: std::sync::OnceLock<LoadGates> = std::sync::OnceLock::new();

    /// Holds every later disk load of `root`'s registry in this context until the gate closes.
    pub fn hold_registry_loads(gcx: &GlobalContext, root: &Path) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        LOAD_GATES
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert((gcx.config_dir.clone(), root.to_path_buf()), gate.clone());
        gate
    }

    pub(super) async fn pass_registry_load_gate(gcx: &GlobalContext, root: &Path) {
        let key = (gcx.config_dir.clone(), root.to_path_buf());
        let gate = LOAD_GATES
            .get()
            .and_then(|gates| gates.lock().unwrap().get(&key).cloned());
        if let Some(gate) = gate {
            let _ = gate.acquire().await;
        }
    }
}

/// The fixtures under the path core's own tests use them by.
#[cfg(all(feature = "test-support", not(test)))]
pub mod tests {
    pub use super::commit_project_registry;
    pub use super::load_gates::hold_registry_loads;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    pub(crate) use super::commit_project_registry;

    type PublicationHook = Box<dyn FnOnce(&GlobalContext, &Path)>;
    thread_local! {
        static PUBLICATION_HOOK: std::cell::RefCell<Option<PublicationHook>> = std::cell::RefCell::new(None);
    }

    pub(super) fn before_registry_publication(
        gcx: &GlobalContext,
        root: &Path,
        registry: &ProjectRegistry,
    ) {
        let hook = PUBLICATION_HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            assert!(!registry.modes.is_empty());
            hook(gcx, root);
        }
    }

    pub(crate) use super::load_gates::hold_registry_loads;

    #[tokio::test(flavor = "current_thread")]
    async fn registry_load_returns_once_while_generations_keep_advancing() {
        fn rearm() {
            PUBLICATION_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(|gcx, _| {
                    gcx.tool_catalog_generations.advance_customization();
                    rearm();
                }));
            });
        }
        let gcx = crate::global_context::tests::make_test_gcx().await;
        rearm();
        let registry = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            get_project_registry_for_root(gcx.clone(), None, false),
        )
        .await
        .expect("a registry load repeated while generations advanced")
        .unwrap();
        PUBLICATION_HOOK.with(|slot| slot.borrow_mut().take());
        assert!(registry.modes.contains_key("agent"));
        assert!(gcx
            .project_registry_cache
            .read()
            .unwrap()
            .get(&gcx.config_dir)
            .is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_registry_load_cannot_replace_published_winner() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        for reload in [false, true] {
            invalidate_all_registry_caches(gcx.clone()).await;
            PUBLICATION_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(|gcx, root| {
                    let mut cache = gcx.project_registry_cache.write().unwrap();
                    cache.cache.clear();
                    gcx.tool_catalog_generations.advance_customization();
                    cache.insert(root.to_path_buf(), ProjectRegistry::default());
                }));
            });
            if reload {
                crate::yaml_configs::customization_service::reload_project(gcx.clone(), &root)
                    .await
                    .unwrap();
            } else {
                let registry =
                    get_project_registry_for_root(gcx.clone(), Some(root.clone()), false)
                        .await
                        .unwrap();
                assert!(registry.modes.is_empty());
            }
            assert!(PUBLICATION_HOOK.with(|slot| slot.borrow().is_none()));
            assert!(gcx
                .project_registry_cache
                .read()
                .unwrap()
                .get(&root)
                .unwrap()
                .registry
                .modes
                .is_empty());
        }
    }

    fn runtime_required_subagent_ids() -> Vec<&'static str> {
        vec![
            "subagent",
            "commit_message",
            "title_generation",
            "kg_enrich",
            "kg_deprecate",
            "code_edit",
            "follow_up",
            "mode_transition",
            "memo_extraction",
        ]
    }

    fn read_default_mode_file(filename: &str) -> String {
        crate::yaml_configs::project_configs_bootstrap::embedded_default("modes", filename)
            .unwrap_or_default()
    }

    fn write_file(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[tokio::test]
    async fn backup_is_not_loaded_as_a_config() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("modes/task_agent.yaml");
        let old = "schema_version: 1\nid: backup_only_mode\nprompt: Local customization\n";
        write_file(&path, old);

        global_configs_try_create_all(temp.path()).await.unwrap();

        let backups: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| {
                entry
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("task_agent.yaml.bak-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(tokio::fs::read(&backups[0]).await.unwrap(), old.as_bytes());
        let yaml_paths = collect_yaml_paths(path.parent().unwrap()).await;
        assert!(yaml_paths.contains(&path));
        assert!(!yaml_paths.contains(&backups[0]));

        let registry = load_registry_from_dir(temp.path()).await;
        assert!(registry.errors.is_empty(), "{:?}", registry.errors);
        assert!(registry.modes.contains_key("task_agent"));
        assert!(!registry.modes.contains_key("backup_only_mode"));
    }

    fn load_default_registry_for_tests() -> ProjectRegistry {
        use crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all;

        let temp_dir = tempfile::tempdir().unwrap();
        let config_dir = temp_dir.path().to_path_buf();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            global_configs_try_create_all(&config_dir).await.unwrap();
            load_registry_from_dir(&config_dir).await
        })
    }

    fn base_agent_mode() -> ModeConfig {
        ModeConfig {
            schema_version: 1,
            id: "agent".to_string(),
            title: "Agent".to_string(),
            description: String::new(),
            specific: false,
            prompt: "base".to_string(),
            plan_template: String::new(),
            tools: vec!["tree".to_string(), "cat".to_string(), "shell".to_string()],
            allow_integrations: true,
            allow_mcp: true,
            allow_subagents: true,
            model_defaults: ModeModelDefaults::default(),
            tool_confirm: ToolConfirmConfig {
                rules: vec![
                    ToolConfirmRule {
                        match_pattern: "tree".to_string(),
                        action: "auto".to_string(),
                    },
                    ToolConfirmRule {
                        match_pattern: "shell".to_string(),
                        action: "ask".to_string(),
                    },
                ],
            },
            thread_defaults: ModeThreadDefaults {
                include_project_info: Some(true),
                auto_approve_editing_tools: Some(true),
                auto_approve_dangerous_commands: Some(false),
            },
            ui: ModeUi::default(),
            base: None,
            match_models: None,
            override_config: None,
        }
    }

    fn mode_override(id: &str, patterns: &[&str], prompt: &str) -> ModeConfig {
        ModeConfig {
            schema_version: 1,
            id: id.to_string(),
            title: String::new(),
            description: String::new(),
            specific: true,
            prompt: String::new(),
            plan_template: String::new(),
            tools: Vec::new(),
            allow_integrations: false,
            allow_mcp: false,
            allow_subagents: false,
            model_defaults: ModeModelDefaults::default(),
            tool_confirm: ToolConfirmConfig::default(),
            thread_defaults: ModeThreadDefaults::default(),
            ui: ModeUi::default(),
            base: Some("agent".to_string()),
            match_models: Some(patterns.iter().map(|pattern| pattern.to_string()).collect()),
            override_config: Some(ModeOverride {
                prompt: Some(prompt.to_string()),
                ..Default::default()
            }),
        }
    }

    fn registry_with_mode_overrides(overrides: Vec<ModeConfig>) -> ProjectRegistry {
        let mut modes = HashMap::new();
        modes.insert("agent".to_string(), base_agent_mode());
        ProjectRegistry {
            modes,
            mode_overrides: overrides,
            ..Default::default()
        }
    }

    fn base_subagent() -> SubagentConfig {
        SubagentConfig {
            schema_version: 1,
            id: "coder".to_string(),
            title: "Base".to_string(),
            description: String::new(),
            specific: false,
            expose_as_tool: false,
            has_code: false,
            tool: None,
            subchat: SubchatConfig::default(),
            messages: SubagentMessages::default(),
            prompts: SubagentPrompts::default(),
            gather_files: GatherFilesConfig::default(),
            tools: Vec::new(),
            base: None,
            match_models: None,
            extra: HashMap::new(),
        }
    }

    fn subagent_override(id: &str, patterns: &[&str], title: &str) -> SubagentConfig {
        SubagentConfig {
            schema_version: 1,
            id: id.to_string(),
            title: title.to_string(),
            description: String::new(),
            specific: true,
            expose_as_tool: false,
            has_code: false,
            tool: None,
            subchat: SubchatConfig::default(),
            messages: SubagentMessages::default(),
            prompts: SubagentPrompts::default(),
            gather_files: GatherFilesConfig::default(),
            tools: Vec::new(),
            base: Some("coder".to_string()),
            match_models: Some(patterns.iter().map(|pattern| pattern.to_string()).collect()),
            extra: HashMap::new(),
        }
    }

    fn exposed_config_subagent(id: &str) -> SubagentConfig {
        SubagentConfig {
            id: id.to_string(),
            expose_as_tool: true,
            ..base_subagent()
        }
    }

    fn assert_mode_inherits_agent_surface(agent: &ModeConfig, resolved: &ModeConfig) {
        assert_eq!(resolved.tools, agent.tools);
        assert_eq!(resolved.allow_integrations, agent.allow_integrations);
        assert_eq!(resolved.allow_mcp, agent.allow_mcp);
        assert_eq!(resolved.allow_subagents, agent.allow_subagents);
        assert_eq!(
            resolved.tool_confirm.rules.len(),
            agent.tool_confirm.rules.len()
        );
        for (resolved_rule, agent_rule) in resolved
            .tool_confirm
            .rules
            .iter()
            .zip(agent.tool_confirm.rules.iter())
        {
            assert_eq!(resolved_rule.match_pattern, agent_rule.match_pattern);
            assert_eq!(resolved_rule.action, agent_rule.action);
        }
        assert_eq!(
            resolved.thread_defaults.include_project_info,
            agent.thread_defaults.include_project_info
        );
        assert_eq!(
            resolved.thread_defaults.auto_approve_editing_tools,
            agent.thread_defaults.auto_approve_editing_tools
        );
        assert_eq!(
            resolved.thread_defaults.auto_approve_dangerous_commands,
            agent.thread_defaults.auto_approve_dangerous_commands
        );
    }

    #[tokio::test]
    async fn imported_competitor_subagent_loads_through_registry() {
        use crate::ext::competitor_import::types::ImportStatus;

        let workspace = tempfile::tempdir().unwrap();
        write_file(
            &workspace.path().join(".claude/agents/registry-reviewer.md"),
            "---\nname: Registry Reviewer\ndescription: Reviews imported registry behavior\ntools:\n  - Read\n  - Grep\n  - Edit\ndenied-tools:\n  - Edit\nmaxTurns: 7\nmodel: sonnet\n---\nUse registry context to review {{task}}.",
        );

        let summary = crate::ext::competitor_import::run_project_import_with_paths(&[workspace
            .path()
            .to_path_buf()])
        .await;
        let registry = load_registry_from_dir(&workspace.path().join(".refact")).await;

        assert_eq!(summary.status_counts.get(&ImportStatus::Created), Some(&1));
        assert!(registry.errors.is_empty(), "{:?}", registry.errors);
        let subagent = registry
            .subagents
            .get("registry-reviewer")
            .expect("imported subagent should load through registry");
        assert_eq!(subagent.schema_version, 2);
        assert_eq!(subagent.title, "Registry Reviewer");
        assert_eq!(subagent.description, "Reviews imported registry behavior");
        assert_eq!(subagent.subchat.max_steps, Some(7));
        assert_eq!(subagent.subchat.model.as_deref(), Some("sonnet"));
        assert_eq!(
            subagent.messages.user_template.as_deref(),
            Some("{{task}}\n")
        );
        assert_eq!(subagent.tools, vec!["cat", "search_pattern"]);
        let tool = subagent.tool.as_ref().unwrap();
        assert!(tool.agentic);
        assert_eq!(tool.required, vec!["task"]);
    }

    #[test]
    fn test_mode_override_specificity_contains_wildcard_beats_broad_family() {
        let registry = registry_with_mode_overrides(vec![
            mode_override(
                "broad_family_agent",
                &["llama*", "qwen*", "phi*"],
                "generic",
            ),
            mode_override("weak_family_agent", &["*7b*", "*mini*"], "weak"),
        ]);

        let llama = resolve_mode_for_model(&registry, "agent", Some("llama-7b"))
            .expect("agent mode should resolve");
        let qwen = resolve_mode_for_model(&registry, "agent", Some("qwen2.5-7b-instruct"))
            .expect("agent mode should resolve");
        let phi = resolve_mode_for_model(&registry, "agent", Some("phi-mini"))
            .expect("agent mode should resolve");
        let generic = resolve_mode_for_model(&registry, "agent", Some("qwen2.5-coder"))
            .expect("agent mode should resolve");

        assert_eq!(llama.prompt, "weak");
        assert_eq!(qwen.prompt, "weak");
        assert_eq!(phi.prompt, "weak");
        assert_eq!(generic.prompt, "generic");
    }

    #[test]
    fn test_mode_override_specificity_exact_beats_broad_wildcard() {
        let registry = registry_with_mode_overrides(vec![
            mode_override("broad_wildcard_agent", &["gpt-5*"], "broad"),
            mode_override("exact_match_agent", &["gpt-5.5"], "exact"),
        ]);

        let resolved = resolve_mode_for_model(&registry, "agent", Some("openai/gpt-5.5"))
            .expect("agent mode should resolve");

        assert_eq!(resolved.prompt, "exact");
    }

    #[test]
    fn test_mode_override_specificity_qwen_provider_pattern_beats_broad() {
        let registry = registry_with_mode_overrides(vec![
            mode_override("broad_family_agent", &["qwen*"], "broad"),
            mode_override(
                "provider_pattern_agent",
                &["qwen3.6-flash", "Qwen/Qwen3.6-*"],
                "specific",
            ),
        ]);

        let exact_resolved = resolve_mode_for_model(&registry, "agent", Some("qwen3.6-flash"))
            .expect("agent mode should resolve");
        let provider_resolved =
            resolve_mode_for_model(&registry, "agent", Some("alibaba/Qwen/Qwen3.6-flash"))
                .expect("agent mode should resolve");

        assert!(model_matches_pattern("qwen3.6-flash", "qwen*"));
        assert!(model_matches_pattern("qwen3.6-flash", "qwen3.6-flash"));
        assert!(model_matches_pattern("alibaba/Qwen/Qwen3.6-flash", "qwen*"));
        assert!(model_matches_pattern(
            "alibaba/Qwen/Qwen3.6-flash",
            "Qwen/Qwen3.6-*"
        ));
        assert_eq!(exact_resolved.prompt, "specific");
        assert_eq!(provider_resolved.prompt, "specific");
    }

    fn mode_override_with_tools(
        id: &str,
        patterns: &[&str],
        tools_replace: Option<&[&str]>,
        tools_add: Option<&[&str]>,
    ) -> ModeConfig {
        let mut overlay = mode_override(id, patterns, "overlay");
        overlay.override_config = Some(ModeOverride {
            prompt: Some("overlay".to_string()),
            tools_replace: tools_replace.map(|tools| tools.iter().map(|t| t.to_string()).collect()),
            tools_add: tools_add.map(|tools| tools.iter().map(|t| t.to_string()).collect()),
            ..Default::default()
        });
        overlay
    }

    #[test]
    fn test_mode_override_specificity_preserves_local_precedence_on_tie() {
        let global =
            registry_with_mode_overrides(vec![mode_override("global", &["gpt-5*"], "global")]);
        let local = ProjectRegistry {
            mode_overrides: vec![mode_override("local", &["gpt-5*"], "local")],
            ..Default::default()
        };
        let merged = merge_registries(global, local);

        let resolved = resolve_mode_for_model(&merged, "agent", Some("gpt-5.5"))
            .expect("agent mode should resolve");

        assert_eq!(resolved.prompt, "local");
    }

    #[test]
    fn test_subagent_override_specificity_uses_best_match() {
        let mut subagents = HashMap::new();
        subagents.insert("coder".to_string(), base_subagent());
        let registry = ProjectRegistry {
            subagents,
            subagent_overrides: vec![
                subagent_override("oss_coder", &["qwen*"], "Broad"),
                subagent_override(
                    "qwen36_coder",
                    &["qwen3.6-flash", "Qwen/Qwen3.6-*"],
                    "Specific",
                ),
            ],
            ..Default::default()
        };

        let exact_resolved = resolve_subagent_for_model(&registry, "coder", Some("qwen3.6-flash"))
            .expect("subagent should resolve");
        let provider_resolved =
            resolve_subagent_for_model(&registry, "coder", Some("alibaba/Qwen/Qwen3.6-flash"))
                .expect("subagent should resolve");

        assert_eq!(exact_resolved.title, "Specific");
        assert_eq!(provider_resolved.title, "Specific");
    }

    #[test]
    fn test_prompt_and_model_defaults_only_mode_override_inherits_agent_surface() {
        let mut overlay = mode_override("provider_agent", &["provider-model*"], "provider");
        overlay
            .override_config
            .as_mut()
            .expect("override config should exist")
            .model_defaults = Some(ModeModelDefaults {
            default: Some(ModelTypeConfig {
                temperature: Some(0.2),
                ..Default::default()
            }),
            ..Default::default()
        });
        let registry = registry_with_mode_overrides(vec![overlay]);
        let agent = registry
            .modes
            .get("agent")
            .expect("base agent should exist")
            .clone();

        let resolved = resolve_mode_for_model(&registry, "agent", Some("provider-model-pro"))
            .expect("agent mode should resolve");

        assert_eq!(resolved.prompt, "provider");
        assert_eq!(
            resolved
                .model_defaults
                .default
                .as_ref()
                .and_then(|defaults| defaults.temperature),
            Some(0.2)
        );
        assert_mode_inherits_agent_surface(&agent, &resolved);
    }

    #[test]
    fn test_match_tool_confirm_action() {
        let rules = vec![
            ToolConfirmRule {
                match_pattern: "tree".to_string(),
                action: "auto".to_string(),
            },
            ToolConfirmRule {
                match_pattern: "search_*".to_string(),
                action: "auto".to_string(),
            },
            ToolConfirmRule {
                match_pattern: "*".to_string(),
                action: "ask".to_string(),
            },
        ];

        assert_eq!(
            match_tool_confirm_action(&rules, "tree"),
            Some("auto".to_string())
        );
        assert_eq!(
            match_tool_confirm_action(&rules, "search_pattern"),
            Some("auto".to_string())
        );
        assert_eq!(
            match_tool_confirm_action(&rules, "shell"),
            Some("ask".to_string())
        );
    }

    #[test]
    fn test_registry_has_runtime_required_subagents() {
        use crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all;

        let temp_dir = tempfile::tempdir().unwrap();
        let config_dir = temp_dir.path();

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let _ = global_configs_try_create_all(config_dir).await;
            let registry = load_registry_from_dir(config_dir).await;

            for id in runtime_required_subagent_ids() {
                assert!(
                    registry.subagents.contains_key(id),
                    "Missing required subagent: {}. Available: {:?}",
                    id,
                    registry.subagents.keys().collect::<Vec<_>>()
                );
            }
        });
    }

    #[test]
    fn test_every_default_mode_has_artifact_instructions_once() {
        let registry = load_default_registry_for_tests();
        assert!(registry.errors.is_empty(), "{:?}", registry.errors);
        assert_eq!(registry.modes.len(), 25);

        for (id, mode) in &registry.modes {
            assert_eq!(
                mode.prompt.matches("%ARTIFACTS_INSTRUCTIONS%").count(),
                1,
                "default mode {id} must include artifact instructions exactly once"
            );
            if let Some(rich) = mode.prompt.find("%RICH_CONTENT_INSTRUCTIONS%") {
                let after_rich = &mode.prompt[rich + "%RICH_CONTENT_INSTRUCTIONS%".len()..];
                assert!(
                    after_rich
                        .trim_start()
                        .starts_with("%ARTIFACTS_INSTRUCTIONS%"),
                    "default mode {id} must place artifact instructions after rich content"
                );
            }
        }
    }

    #[test]
    fn test_default_subagent_is_unified_and_not_yaml_tool_exposed() {
        let registry = load_default_registry_for_tests();
        assert!(registry.errors.is_empty(), "{:?}", registry.errors);

        let subagent = registry
            .subagents
            .get("subagent")
            .expect("subagent should load");
        assert_eq!(subagent.schema_version, 14);
        assert!(!subagent.expose_as_tool);
        assert!(subagent.description.contains("background"));
        assert!(subagent
            .messages
            .system_prompt
            .as_deref()
            .unwrap_or_default()
            .contains("validate_goal"));
        assert!(subagent.tools.contains(&"apply_patch".to_string()));
        assert_eq!(subagent.subchat.autonomous_no_confirm, Some(true));
        assert_eq!(subagent.subchat.auto_approve_editing_tools, Some(true));
        assert_eq!(subagent.subchat.auto_approve_dangerous_commands, Some(true));
    }

    #[test]
    fn test_builtin_subagent_tool_ids_are_not_exposed_as_config_tools() {
        for id in [
            "subagent",
            "agent_list",
            "agent_status",
            "wait",
            "agent_result",
            "agent_cancel",
        ] {
            let config = exposed_config_subagent(id);
            assert!(is_builtin_subagent_tool_id(id));
            assert!(!should_expose_subagent_as_config_tool(&config));
        }

        let config = exposed_config_subagent("project_researcher");
        assert!(should_expose_subagent_as_config_tool(&config));
    }
}
