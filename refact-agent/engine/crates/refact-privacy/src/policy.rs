use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct PrivacyPolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub blocked: Vec<String>,
    pub zones: Vec<Zone>,
    pub tool_access: ToolAccess,
}

impl PrivacyPolicy {
    pub fn filename_filter_enabled(&self) -> bool {
        self.enabled.unwrap_or_else(|| {
            self.blocked
                .iter()
                .any(|pattern| !pattern.trim().is_empty())
                || self.zones.iter().any(|zone| {
                    if zone.name == "normal" {
                        // Normal is also the fallback, even when it has no patterns.
                        !zone.send_to.iter().any(|destination| destination == "*")
                            || zone.patterns.iter().any(|pattern| {
                                !pattern.trim().is_empty()
                                    && !matches!(pattern.as_str(), "*" | "**")
                            })
                    } else {
                        zone.patterns
                            .iter()
                            .any(|pattern| !pattern.trim().is_empty())
                    }
                })
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ToolAccess {
    pub providers: BTreeMap<String, ProviderToolAccess>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProviderToolAccess {
    pub mcp: Vec<String>,
}

impl Default for ProviderToolAccess {
    fn default() -> Self {
        Self {
            mcp: vec!["*".to_string()],
        }
    }
}

impl ToolAccess {
    pub fn mcp_allowed(&self, provider: &str, server: &str) -> bool {
        match self.providers.get(provider) {
            None => true,
            Some(access) => access
                .mcp
                .iter()
                .any(|allowed| allowed == "*" || allowed == server),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Zone {
    pub name: String,
    pub patterns: Vec<String>,
    pub send_to: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyPrivacyPolicy {
    pub blocked: Vec<String>,
    pub only_send_to_servers_i_control: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PolicyLoad {
    pub policy: Arc<PrivacyPolicy>,
    pub error: Option<String>,
    pub source_paths: Vec<PathBuf>,
    pub project_policies: BTreeMap<PathBuf, Arc<PrivacyPolicy>>,
    /// Project files that failed to load. A project absent from `project_policies` contributes
    /// nothing and its paths must be refused; otherwise its last valid contribution is retained.
    pub project_errors: BTreeMap<PathBuf, String>,
    /// The project policy files this load considered, present or not.
    pub project_paths: Vec<PathBuf>,
}

impl Default for PolicyLoad {
    fn default() -> Self {
        Self {
            policy: Arc::new(PrivacyPolicy::default()),
            error: None,
            source_paths: Vec::new(),
            project_policies: BTreeMap::new(),
            project_errors: BTreeMap::new(),
            project_paths: Vec::new(),
        }
    }
}

impl PolicyLoad {
    fn failed(previous: Option<&Self>, error: String, source_paths: Vec<PathBuf>) -> Self {
        Self {
            policy: previous
                .map(|load| load.policy.clone())
                .unwrap_or_else(|| Arc::new(PrivacyPolicy::default())),
            error: Some(error),
            source_paths,
            project_policies: previous
                .map(|load| load.project_policies.clone())
                .unwrap_or_default(),
            project_errors: previous
                .map(|load| load.project_errors.clone())
                .unwrap_or_default(),
            project_paths: previous
                .map(|load| load.project_paths.clone())
                .unwrap_or_default(),
        }
    }

    /// Project files that failed with no valid contribution to retain.
    pub fn unavailable_projects(&self) -> impl Iterator<Item = (&PathBuf, &String)> {
        self.project_errors
            .iter()
            .filter(|(path, _)| !self.project_policies.contains_key(*path))
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct PolicyConfig {
    enabled: Option<bool>,
    blocked: Vec<String>,
    zones: Vec<Zone>,
    tool_access: ToolAccess,
    #[serde(rename = "only_send_to_servers_I_control")]
    only_send_to_servers_i_control: Option<Vec<String>>,
}

fn default_normal_zone() -> Zone {
    Zone {
        name: "normal".to_string(),
        patterns: vec!["*".to_string()],
        send_to: vec!["*".to_string()],
    }
}

pub fn migrate_legacy(legacy: LegacyPrivacyPolicy) -> PrivacyPolicy {
    let mut zones = Vec::new();
    if !legacy.only_send_to_servers_i_control.is_empty() {
        zones.push(Zone {
            name: "only_send_to_servers_i_control".to_string(),
            patterns: legacy.only_send_to_servers_i_control,
            send_to: Vec::new(),
        });
    }
    zones.push(default_normal_zone());
    PrivacyPolicy {
        enabled: None,
        blocked: legacy.blocked,
        zones,
        tool_access: ToolAccess::default(),
    }
}

pub fn merge_project(global: &PrivacyPolicy, project: &PrivacyPolicy) -> PrivacyPolicy {
    let mut merged = global.clone();

    for (provider, project_access) in &project.tool_access.providers {
        let merged_access = merged
            .tool_access
            .providers
            .entry(provider.clone())
            .or_default();
        merged_access.mcp = intersect_destinations(&merged_access.mcp, &project_access.mcp);
    }

    if !project.filename_filter_enabled() {
        return merged;
    }
    if !global.filename_filter_enabled() {
        // Project rules may tighten the policy without reactivating dormant global rules.
        merged.blocked.clear();
        merged.zones = vec![default_normal_zone()];
    }
    union_patterns(&mut merged.blocked, &project.blocked);

    for project_zone in &project.zones {
        if let Some(global_zone) = merged
            .zones
            .iter_mut()
            .find(|zone| zone.name == project_zone.name)
        {
            union_patterns(&mut global_zone.patterns, &project_zone.patterns);
            global_zone.send_to =
                intersect_destinations(&global_zone.send_to, &project_zone.send_to);
            continue;
        }

        let mut new_zone = project_zone.clone();
        new_zone.send_to.clear();
        let insert_at = merged
            .zones
            .iter()
            .position(|zone| zone.name == "normal")
            .unwrap_or(merged.zones.len());
        merged.zones.insert(insert_at, new_zone);
    }

    if !merged.filename_filter_enabled() {
        merged.enabled = Some(true);
    }
    merged
}

pub fn parse_policy_yaml(content: &str) -> Result<PrivacyPolicy, String> {
    let document = serde_yaml::from_str::<serde_yaml::Value>(content)
        .map_err(|error| format!("invalid privacy YAML: {error}"))?;
    let policy_value = document
        .as_mapping()
        .and_then(|mapping| mapping.get(serde_yaml::Value::String("privacy_rules".to_string())))
        .cloned()
        .unwrap_or(document);
    let config = serde_yaml::from_value::<PolicyConfig>(policy_value)
        .map_err(|error| format!("invalid privacy policy: {error}"))?;

    if config.zones.is_empty() {
        let mut migrated = migrate_legacy(LegacyPrivacyPolicy {
            blocked: config.blocked,
            only_send_to_servers_i_control: config
                .only_send_to_servers_i_control
                .unwrap_or_default(),
        });
        migrated.enabled = config.enabled;
        migrated.tool_access = config.tool_access;
        return Ok(migrated);
    }

    let mut policy = PrivacyPolicy {
        enabled: config.enabled,
        blocked: config.blocked,
        zones: config.zones,
        tool_access: config.tool_access,
    };
    if let Some(patterns) = config.only_send_to_servers_i_control {
        let legacy = migrate_legacy(LegacyPrivacyPolicy {
            blocked: Vec::new(),
            only_send_to_servers_i_control: patterns,
        });
        for zone in legacy.zones {
            if zone.name == "normal"
                && policy
                    .zones
                    .iter()
                    .any(|existing| existing.name == "normal")
            {
                continue;
            }
            if let Some(existing) = policy
                .zones
                .iter_mut()
                .find(|existing| existing.name == zone.name)
            {
                union_patterns(&mut existing.patterns, &zone.patterns);
                existing.send_to.clear();
            } else {
                let insert_at = policy
                    .zones
                    .iter()
                    .position(|existing| existing.name == "normal")
                    .unwrap_or(policy.zones.len());
                policy.zones.insert(insert_at, zone);
            }
        }
    }

    Ok(policy)
}

pub async fn load_policy(
    global_path: &Path,
    project_paths: &[PathBuf],
    previous: Option<&PolicyLoad>,
) -> PolicyLoad {
    let mut source_paths = vec![global_path.to_path_buf()];
    let global_content = match tokio::fs::read_to_string(global_path).await {
        Ok(content) => content,
        Err(error) => {
            return PolicyLoad::failed(
                previous,
                format!("failed to read {}: {error}", global_path.display()),
                source_paths,
            );
        }
    };
    let mut policy = match parse_policy_yaml(&global_content) {
        Ok(policy) => policy,
        Err(error) => {
            return PolicyLoad::failed(
                previous,
                format!("failed to parse {}: {error}", global_path.display()),
                source_paths,
            );
        }
    };

    let mut project_policies = BTreeMap::new();
    let mut project_errors = BTreeMap::new();
    for project_path in project_paths {
        let candidate = match tokio::fs::read_to_string(project_path).await {
            Ok(content) => {
                parse_policy_yaml(&content).map_err(|error| format!("failed to parse: {error}"))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => Err(format!("failed to read: {error}")),
        };
        source_paths.push(project_path.clone());
        let candidate = candidate.and_then(|project| {
            let merged = merge_project(&policy, &project);
            merged
                .compile()
                .map_err(|error| format!("failed to compile: {error}"))?;
            Ok((Arc::new(project), merged))
        });
        let (project, merged) = match candidate {
            Ok(candidate) => candidate,
            Err(error) => {
                let message = format!("{}: {error}", project_path.display());
                project_errors.insert(project_path.clone(), message);
                let Some(known) = previous.and_then(|load| load.project_policies.get(project_path))
                else {
                    continue;
                };
                (known.clone(), merge_project(&policy, known))
            }
        };
        project_policies.insert(project_path.clone(), project);
        policy = merged;
    }

    if let Err(error) = policy.compile() {
        return PolicyLoad::failed(
            previous,
            format!("failed to compile privacy policy: {error}"),
            source_paths,
        );
    }

    PolicyLoad {
        policy: Arc::new(policy),
        error: None,
        source_paths,
        project_policies,
        project_errors,
        project_paths: project_paths.to_vec(),
    }
}

fn union_patterns(target: &mut Vec<String>, additions: &[String]) {
    let mut seen = target.iter().cloned().collect::<HashSet<_>>();
    target.extend(
        additions
            .iter()
            .filter(|pattern| seen.insert((*pattern).clone()))
            .cloned(),
    );
}

fn intersect_destinations(global: &[String], project: &[String]) -> Vec<String> {
    if project.iter().any(|destination| destination == "*") {
        return deduplicate(global);
    }
    if global.iter().any(|destination| destination == "*") {
        return deduplicate(project);
    }
    let project = project.iter().collect::<HashSet<_>>();
    deduplicate(
        &global
            .iter()
            .filter(|destination| project.contains(destination))
            .cloned()
            .collect::<Vec<_>>(),
    )
}

fn deduplicate(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .iter()
        .filter(|value| seen.insert((*value).clone()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(name: &str, patterns: &[&str], send_to: &[&str]) -> Zone {
        Zone {
            name: name.to_string(),
            patterns: patterns.iter().map(|value| (*value).to_string()).collect(),
            send_to: send_to.iter().map(|value| (*value).to_string()).collect(),
        }
    }

    #[test]
    fn project_merge_unions_patterns_and_intersects_destinations() {
        let global = PrivacyPolicy {
            enabled: None,
            blocked: vec!["global.key".to_string()],
            zones: vec![
                zone("secrets", &[".env"], &["a", "b"]),
                zone("normal", &["*"], &["*"]),
            ],
            tool_access: ToolAccess::default(),
        };
        let project = PrivacyPolicy {
            enabled: None,
            blocked: vec!["project.key".to_string()],
            zones: vec![zone("secrets", &["*.pem"], &["b", "c"])],
            tool_access: ToolAccess::default(),
        };

        let merged = merge_project(&global, &project);

        assert_eq!(merged.blocked, vec!["global.key", "project.key"]);
        assert_eq!(merged.zones[0].patterns, vec![".env", "*.pem"]);
        assert_eq!(merged.zones[0].send_to, vec!["b"]);
        assert!(merged.filename_filter_enabled());

        let disabled = PrivacyPolicy {
            enabled: Some(false),
            ..project.clone()
        };
        assert_eq!(merge_project(&global, &disabled), global);
        let disabled = PrivacyPolicy {
            enabled: Some(false),
            ..global
        };
        let merged = merge_project(&disabled, &project);
        assert!(merged.filename_filter_enabled());
        assert_eq!(merged.blocked, vec!["project.key"]);
    }

    #[test]
    fn project_cannot_add_destination_or_delete_zone() {
        let global = PrivacyPolicy {
            enabled: None,
            blocked: Vec::new(),
            zones: vec![
                zone("secrets", &[".env"], &["trusted"]),
                zone("internal", &["internal/**"], &[]),
                zone("normal", &["*"], &["*"]),
            ],

            tool_access: ToolAccess::default(),
        };
        let project = PrivacyPolicy {
            enabled: None,
            blocked: Vec::new(),
            zones: vec![
                zone("secrets", &["*.key"], &["trusted", "untrusted"]),
                zone("project_only", &["project/**"], &["untrusted"]),
            ],
            tool_access: ToolAccess::default(),
        };

        let merged = merge_project(&global, &project);

        assert!(merged.zones.iter().any(|zone| zone.name == "internal"));
        let secrets = merged
            .zones
            .iter()
            .find(|zone| zone.name == "secrets")
            .unwrap();
        assert_eq!(secrets.send_to, vec!["trusted"]);
        let project_only = merged
            .zones
            .iter()
            .find(|zone| zone.name == "project_only")
            .unwrap();
        assert!(project_only.send_to.is_empty());
    }

    #[test]
    fn legacy_only_controlled_list_migrates_to_guarded_zone() {
        let policy = parse_policy_yaml(
            "privacy_rules:\n  blocked: []\n  only_send_to_servers_I_control:\n    - a.txt\n",
        )
        .unwrap();

        let migrated = policy
            .zones
            .iter()
            .find(|zone| zone.name == "only_send_to_servers_i_control")
            .unwrap();
        assert_eq!(migrated.patterns, vec!["a.txt"]);
        assert!(migrated.send_to.is_empty());
        assert!(policy.zones.iter().any(|zone| zone.name == "normal"));
        assert!(policy.filename_filter_enabled());

        let disabled = PrivacyPolicy {
            enabled: Some(false),
            ..policy
        };
        let reloaded = parse_policy_yaml(&serde_yaml::to_string(&disabled).unwrap()).unwrap();
        assert_eq!(reloaded, disabled);
        assert!(!reloaded.filename_filter_enabled());
    }

    #[test]
    fn listed_provider_is_limited_to_its_servers() {
        let access = ToolAccess {
            providers: BTreeMap::from([(
                "openai_codex".to_string(),
                ProviderToolAccess {
                    mcp: vec!["github".to_string()],
                },
            )]),
        };

        assert!(access.mcp_allowed("openai_codex", "github"));
        assert!(!access.mcp_allowed("openai_codex", "postgres"));
        assert!(access.mcp_allowed("ollama", "postgres"));
    }

    #[test]
    fn project_can_only_narrow_provider_mcp_access() {
        let global = PrivacyPolicy {
            tool_access: ToolAccess {
                providers: BTreeMap::from([(
                    "openai_codex".to_string(),
                    ProviderToolAccess {
                        mcp: vec!["github".to_string(), "fetch".to_string()],
                    },
                )]),
            },
            ..PrivacyPolicy::default()
        };
        let project = PrivacyPolicy {
            tool_access: ToolAccess {
                providers: BTreeMap::from([
                    (
                        "openai_codex".to_string(),
                        ProviderToolAccess {
                            mcp: vec!["fetch".to_string(), "postgres".to_string()],
                        },
                    ),
                    (
                        "ollama".to_string(),
                        ProviderToolAccess {
                            mcp: vec!["github".to_string()],
                        },
                    ),
                ]),
            },
            ..PrivacyPolicy::default()
        };

        let merged = merge_project(&global, &project);

        assert_eq!(
            merged.tool_access.providers["openai_codex"].mcp,
            vec!["fetch"]
        );
        assert_eq!(merged.tool_access.providers["ollama"].mcp, vec!["github"]);
        assert!(!merged.tool_access.mcp_allowed("openai_codex", "postgres"));
        assert!(!merged.tool_access.mcp_allowed("ollama", "postgres"));
    }

    #[test]
    fn tool_access_survives_legacy_migration() {
        let policy = parse_policy_yaml(
            "privacy_rules:\n  blocked: []\n  subagents:\n    report_declassifies: false\n  tool_access:\n    providers:\n      openai_codex:\n        mcp: ['github']\n",
        )
        .unwrap();

        assert!(policy.zones.iter().any(|zone| zone.name == "normal"));
        assert!(!policy.filename_filter_enabled());
        assert!(policy.tool_access.mcp_allowed("openai_codex", "github"));
        assert!(!policy.tool_access.mcp_allowed("openai_codex", "postgres"));
    }

    #[tokio::test]
    async fn broken_yaml_keeps_last_known_good_policy() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("privacy.yaml");
        tokio::fs::write(
            &global,
            "privacy_rules:\n  zones:\n    - name: normal\n      patterns: ['*']\n      send_to: ['*']\n",
        )
        .await
        .unwrap();
        let loaded = load_policy(&global, &[], None).await;
        assert!(loaded.error.is_none());

        tokio::fs::write(&global, "privacy_rules: [").await.unwrap();
        let failed = load_policy(&global, &[], Some(&loaded)).await;

        assert!(Arc::ptr_eq(&failed.policy, &loaded.policy));
        assert!(failed.error.is_some());
        assert_eq!(failed.source_paths, vec![global]);
    }

    #[tokio::test]
    async fn broken_project_is_reported_without_failing_the_load() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("privacy.yaml");
        let good = temp.path().join("good.yaml");
        let bad = temp.path().join("bad.yaml");
        tokio::fs::write(&global, "blocked: [global.txt]\n")
            .await
            .unwrap();
        tokio::fs::write(&good, "blocked: [good.txt]\n")
            .await
            .unwrap();
        tokio::fs::write(&bad, "blocked: [bad.txt]\n")
            .await
            .unwrap();
        let projects = [good.clone(), bad.clone()];
        let loaded = load_policy(&global, &projects, None).await;
        assert!(loaded.error.is_none() && loaded.project_errors.is_empty());

        tokio::fs::write(&bad, "privacy_rules: [").await.unwrap();
        let retained = load_policy(&global, &projects, Some(&loaded)).await;
        assert!(retained.error.is_none());
        assert!(retained.project_errors.contains_key(&bad));
        assert_eq!(retained.unavailable_projects().count(), 0);
        assert!(retained.policy.blocked.contains(&"bad.txt".to_string()));

        let cold = load_policy(&global, &projects, None).await;
        assert!(cold.error.is_none());
        let unavailable = cold
            .unavailable_projects()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        assert_eq!(unavailable, vec![bad]);
        assert!(cold.policy.blocked.contains(&"good.txt".to_string()));
        assert!(!cold.policy.blocked.contains(&"bad.txt".to_string()));
    }
}
