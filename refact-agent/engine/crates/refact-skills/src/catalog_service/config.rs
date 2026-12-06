use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncReadExt;

use crate::catalog::{
    bounded, description, github_tree_candidate, safe_segment, CatalogDiagnostic, CatalogItem,
    CatalogKind, CatalogProvider, ResolutionCandidate,
};

const MAX_CONFIG_BYTES: usize = 512 * 1024;
const MAX_CUSTOM_PROVIDERS: usize = 4;
const MAX_CUSTOM_ITEMS: usize = 100;
const OPENAI_REPO: &str = "https://github.com/openai/plugins";
pub const CONFIG_FILENAME: &str = "skill_catalogs.json";

#[derive(Default)]
pub struct CatalogConfig {
    enabled: HashMap<CatalogProvider, bool>,
    pub(super) custom: Vec<CustomCatalog>,
}

pub(super) struct CustomCatalog {
    pub id: String,
    pub label: String,
    pub items: Vec<CatalogItem>,
    pub enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    version: u32,
    #[serde(default)]
    enabled: HashMap<CatalogProvider, bool>,
    #[serde(default)]
    custom: Vec<CustomEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomEntry {
    id: String,
    label: String,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    items: Vec<CustomItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomItem {
    id: String,
    name: String,
    description: Option<String>,
    github_skill_url: String,
}

fn enabled_by_default() -> bool {
    true
}

impl CatalogConfig {
    /// Read only the explicitly configured user settings directory, never the
    /// open project. No feed requests, redirects, or custom credentials.
    pub async fn load(config_dir: &Path) -> Result<Self, CatalogDiagnostic> {
        use CatalogDiagnostic::InvalidConfiguration;
        let path = config_dir.join(CONFIG_FILENAME);
        let meta = match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(_) => return Err(InvalidConfiguration),
        };
        if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES as u64 {
            return Err(InvalidConfiguration);
        }
        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|_| InvalidConfiguration)?;
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| InvalidConfiguration)?;
        Self::from_json(&bytes)
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, CatalogDiagnostic> {
        use CatalogDiagnostic::InvalidConfiguration;
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err(InvalidConfiguration);
        }
        let settings: Settings = serde_json::from_slice(bytes).map_err(|_| InvalidConfiguration)?;
        if settings.version != 1
            || settings.enabled.contains_key(&CatalogProvider::Custom)
            || settings.custom.len() > MAX_CUSTOM_PROVIDERS
        {
            return Err(InvalidConfiguration);
        }
        let mut seen = HashSet::new();
        let mut custom = Vec::new();
        for entry in settings.custom {
            if !safe_segment(&entry.id)
                || !bounded(&entry.label, 128)
                || entry.items.len() > MAX_CUSTOM_ITEMS
                || !seen.insert(entry.id.clone())
            {
                return Err(InvalidConfiguration);
            }
            let mut item_ids = HashSet::new();
            let mut items = Vec::new();
            for item in entry.items {
                if !safe_segment(&item.id)
                    || !bounded(&item.name, 256)
                    || !item_ids.insert(item.id.clone())
                {
                    return Err(InvalidConfiguration);
                }
                let resolution = github_tree_candidate(&Value::String(item.github_skill_url))
                    .ok_or(InvalidConfiguration)?;
                items.push(CatalogItem {
                    provider_id: CatalogProvider::Custom,
                    kind: CatalogKind::Skill,
                    external_id: item.id,
                    name: item.name,
                    description: item
                        .description
                        .and_then(|d| description(&Value::String(d))),
                    version: None,
                    catalog_url: None,
                    resolution: Some(resolution),
                });
            }
            custom.push(CustomCatalog {
                id: format!("custom:{}", entry.id),
                label: entry.label,
                items,
                enabled: entry.enabled,
            });
        }
        Ok(Self {
            enabled: settings.enabled,
            custom,
        })
    }

    pub(super) fn is_enabled(&self, provider: CatalogProvider) -> bool {
        self.enabled.get(&provider).copied().unwrap_or(true)
    }
}

#[derive(Deserialize)]
struct OpenAiSnapshot {
    repository: String,
    commit: String,
    paths: Vec<String>,
}

pub(super) fn openai_snapshot() -> &'static [CatalogItem] {
    static SNAPSHOT: OnceLock<Vec<CatalogItem>> = OnceLock::new();
    SNAPSHOT.get_or_init(|| {
        let snapshot: OpenAiSnapshot =
            serde_json::from_str(include_str!("../../data/openai-plugins.json"))
                .expect("valid bundled OpenAI Plugins snapshot");
        assert!(
            snapshot.repository == OPENAI_REPO
                && snapshot.commit.len() == 40
                && snapshot.commit.bytes().all(|b| b.is_ascii_hexdigit())
                && snapshot.paths.len() <= 1024
        );
        snapshot
            .paths
            .into_iter()
            .map(|path| {
                assert!(bounded(&path, 512) && path.split('/').all(safe_segment));
                let name = path
                    .rsplit('/')
                    .next()
                    .expect("nonempty skill path")
                    .split('-')
                    .map(|word| {
                        let mut chars = word.chars();
                        chars
                            .next()
                            .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                CatalogItem {
                    provider_id: CatalogProvider::OpenAiPlugins,
                    kind: CatalogKind::Skill,
                    external_id: path.clone(),
                    name,
                    description: None,
                    version: None,
                    catalog_url: None,
                    resolution: Some(ResolutionCandidate::GitTreeSkill {
                        repository: snapshot.repository.clone(),
                        commit: snapshot.commit.clone(),
                        path,
                    }),
                }
            })
            .collect()
    })
}
