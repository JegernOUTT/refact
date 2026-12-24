use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::app_state::AppState;
use crate::ext::plugins::marketplace_cache_dir;
use crate::ext::config_dirs::collect_md_files_recursive;
use crate::ext::slash_commands::parse_frontmatter_and_body;
use crate::ext::yaml_util::{yaml_str, yaml_str_list};
use crate::files_correction::get_project_dirs;
use crate::ext::slash_cache::invalidate_slash_cache;

const MARKETPLACE_SIZE_LIMIT: u64 = 50 * 1024 * 1024;
const SOURCES_FILENAME: &str = "extensions_marketplace_sources.json";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MarketplaceKind {
    Skill,
    Command,
    Subagent,
}

impl MarketplaceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MarketplaceKind::Skill => "skill",
            MarketplaceKind::Command => "command",
            MarketplaceKind::Subagent => "subagent",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MarketplaceSourceKind {
    BuiltinEmbedded,
    BuiltinGithub,
    UserGithub,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MarketplaceParserMode {
    Manifest,
    Scan,
    Overlay,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionsMarketplaceSource {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub enabled: bool,
    pub builtin: bool,
    pub removable: bool,
    pub source_kind: MarketplaceSourceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default)]
    pub supported_kinds: Vec<MarketplaceKind>,
    pub parser_mode: MarketplaceParserMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExtensionsMarketplaceSourcesDb {
    #[serde(default)]
    pub sources: Vec<ExtensionsMarketplaceSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExtensionsMarketplaceManifest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub owner: Option<ExtensionsMarketplaceOwner>,
    #[serde(default)]
    pub skills: Vec<MarketplaceManifestItem>,
    #[serde(default)]
    pub commands: Vec<MarketplaceManifestItem>,
    #[serde(default)]
    pub subagents: Vec<MarketplaceManifestItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExtensionsMarketplaceOwner {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MarketplaceItemParam {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MarketplaceManifestItem {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub path: String,
    #[serde(default)]
    pub publisher: String,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub params: Vec<MarketplaceItemParam>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MarketplaceItem {
    pub id: String,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub publisher: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    pub kind: MarketplaceKind,
    pub source_id: String,
    pub source_label: String,
    pub path: String,
    #[serde(default)]
    pub installed_scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_preview: Option<String>,
    #[serde(default)]
    pub params: Vec<MarketplaceItemParam>,
}

#[derive(Debug, Clone)]
pub struct ResolvedMarketplaceItem {
    pub item: MarketplaceItem,
    pub abs_path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListedMarketplaceSource {
    pub id: String,
    pub label: String,
    pub description: String,
    pub enabled: bool,
    pub builtin: bool,
    pub removable: bool,
    pub source_kind: MarketplaceSourceKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default)]
    pub supported_kinds: Vec<MarketplaceKind>,
    pub parser_mode: MarketplaceParserMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub item_count: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InstallMarketplaceItemRequest {
    pub source_id: String,
    pub item_id: String,
    pub scope: String,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub params: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallMarketplaceItemResponse {
    pub installed: bool,
    pub scope: String,
    pub file_path: String,
    pub item_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaveMarketplaceSourceRequest {
    pub url: String,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConfigureMarketplaceSourceRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
}

pub fn extensions_marketplace_sources_path(config_dir: &Path) -> PathBuf {
    config_dir.join(SOURCES_FILENAME)
}

#[derive(Debug, Deserialize)]
struct ExtensionsMarketplaceSourcesIndex {
    sources: Vec<ExtensionsMarketplaceSource>,
}

fn builtin_sources() -> Vec<ExtensionsMarketplaceSource> {
    serde_json::from_str::<ExtensionsMarketplaceSourcesIndex>(include_str!(
        "../yaml_configs/extensions_marketplace_sources.json"
    ))
    .expect("bundled extensions_marketplace_sources.json must be valid JSON")
    .sources
}

pub async fn load_sources_db(config_dir: &Path) -> Result<ExtensionsMarketplaceSourcesDb, String> {
    let path = extensions_marketplace_sources_path(config_dir);
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => serde_json::from_str::<ExtensionsMarketplaceSourcesDb>(&content)
            .map_err(|e| format!("extensions marketplace sources are corrupt: {}", e)),
        Err(_) => Ok(ExtensionsMarketplaceSourcesDb::default()),
    }
}

pub async fn save_sources_db(
    config_dir: &Path,
    db: &ExtensionsMarketplaceSourcesDb,
) -> Result<(), String> {
    let path = extensions_marketplace_sources_path(config_dir);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("create dir {:?}: {}", parent, e))?;
    }
    let content = serde_json::to_string_pretty(db)
        .map_err(|e| format!("serialize marketplace sources: {}", e))?;
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, &content)
        .await
        .map_err(|e| format!("write {:?}: {}", tmp, e))?;
    tokio::fs::rename(&tmp, &path)
        .await
        .map_err(|e| format!("rename {:?} -> {:?}: {}", tmp, path, e))?;
    Ok(())
}

pub async fn load_all_sources(
    config_dir: &Path,
) -> Result<Vec<ExtensionsMarketplaceSource>, String> {
    let db = load_sources_db(config_dir).await?;
    let mut map: HashMap<String, ExtensionsMarketplaceSource> = HashMap::new();
    for src in builtin_sources() {
        map.insert(src.id.clone(), src);
    }
    for src in db.sources {
        map.insert(src.id.clone(), src);
    }
    let mut out: Vec<ExtensionsMarketplaceSource> = map.into_values().collect();
    out.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(out)
}

pub async fn save_user_source(
    config_dir: &Path,
    src: ExtensionsMarketplaceSource,
) -> Result<ExtensionsMarketplaceSource, String> {
    let mut db = load_sources_db(config_dir).await?;
    db.sources.retain(|s| s.id != src.id);
    db.sources.push(src.clone());
    save_sources_db(config_dir, &db).await?;
    Ok(src)
}

pub async fn configure_source(
    config_dir: &Path,
    id: &str,
    enabled: Option<bool>,
) -> Result<(), String> {
    let mut db = load_sources_db(config_dir).await?;
    if let Some(src) = db.sources.iter_mut().find(|s| s.id == id) {
        if let Some(v) = enabled {
            src.enabled = v;
        }
        return save_sources_db(config_dir, &db).await;
    }
    let builtins = builtin_sources();
    let Some(mut builtin) = builtins.into_iter().find(|s| s.id == id) else {
        return Err(format!("source '{}' not found", id));
    };
    if let Some(v) = enabled {
        builtin.enabled = v;
    }
    db.sources.retain(|s| s.id != id);
    db.sources.push(builtin);
    save_sources_db(config_dir, &db).await
}

pub async fn delete_user_source(config_dir: &Path, id: &str) -> Result<(), String> {
    if builtin_sources().iter().any(|s| s.id == id) {
        return Err("cannot delete builtin source".to_string());
    }
    let mut db = load_sources_db(config_dir).await?;
    let before = db.sources.len();
    db.sources.retain(|s| s.id != id);
    if db.sources.len() == before {
        return Err(format!("source '{}' not found", id));
    }
    save_sources_db(config_dir, &db).await
}

pub fn normalize_github_source(input: &str) -> Result<(String, String), String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("GitHub URL is empty".to_string());
    }
    let owner_repo = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let url = Url::parse(trimmed).map_err(|e| format!("invalid GitHub URL: {}", e))?;
        if url.host_str() != Some("github.com") {
            return Err("only github.com repo URLs are supported".to_string());
        }
        let segs: Vec<String> = url
            .path_segments()
            .map(|s| s.filter(|v| !v.is_empty()).map(|v| v.to_string()).collect())
            .unwrap_or_default();
        if segs.len() != 2 {
            return Err(
                "GitHub URL must point to a repo root like https://github.com/owner/repo"
                    .to_string(),
            );
        }
        format!("{}/{}", segs[0], segs[1].trim_end_matches(".git"))
    } else {
        trimmed.trim_end_matches(".git").to_string()
    };
    validate_github_repo(&owner_repo)?;
    Ok((
        owner_repo.clone(),
        format!("https://github.com/{}", owner_repo),
    ))
}

pub fn validate_github_repo(source: &str) -> Result<(), String> {
    let parts: Vec<&str> = source.split('/').collect();
    let valid = parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
        });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid GitHub source format '{}': must be 'owner/repo'",
            source
        ))
    }
}

pub fn source_id_from_repo(owner_repo: &str) -> String {
    owner_repo
        .to_lowercase()
        .replace(['/', '.', '_'], "-")
        .replace("--", "-")
}

pub(super) fn is_local_source(source: &str) -> bool {
    source.starts_with('/')
        || source.starts_with("./")
        || source.starts_with("../")
        || Path::new(source).is_absolute()
}

pub fn source_cache_dir(cache_dir: &Path, id: &str) -> PathBuf {
    marketplace_cache_dir(cache_dir, id)
}

fn make_body_preview(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(300).collect())
    }
}

fn yaml_params(doc: &serde_yaml::Value) -> Vec<MarketplaceItemParam> {
    let arr = match doc.get("params").and_then(|v| v.as_sequence()) {
        Some(v) => v,
        None => return Vec::new(),
    };
    arr.iter()
        .filter_map(|p| {
            let name = p.get("name").and_then(|v| v.as_str())?.to_string();
            let label = p
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(&name)
                .to_string();
            let default = p
                .get("default")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let required = p.get("required").and_then(|v| v.as_bool()).unwrap_or(false);
            Some(MarketplaceItemParam {
                name,
                label,
                default,
                required,
            })
        })
        .collect()
}

fn substitute_params(content: &str, params: &HashMap<String, String>) -> String {
    let mut result = content.to_string();
    for (key, value) in params {
        let placeholder = format!("{{{{{}}}}}", key);
        result = result.replace(&placeholder, value);
    }
    result
}

pub async fn refresh_source_cache(
    config_dir: &Path,
    cache_dir: &Path,
    id: &str,
) -> Result<(), String> {
    let sources = load_all_sources(config_dir).await?;
    let source = sources
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| format!("source '{}' not found", id))?;
    match source.source_kind {
        MarketplaceSourceKind::BuiltinEmbedded => {
            Err("embedded sources cannot be refreshed".to_string())
        }
        MarketplaceSourceKind::BuiltinGithub | MarketplaceSourceKind::UserGithub => {
            if source
                .repo_url
                .as_deref()
                .map(is_local_source)
                .unwrap_or(false)
            {
                return Ok(());
            }
            fetch_source_to_cache(&source, cache_dir, id).await?;
            Ok(())
        }
    }
}

async fn fetch_source_to_cache(
    source: &ExtensionsMarketplaceSource,
    cache_dir: &Path,
    tmp_name: &str,
) -> Result<PathBuf, String> {
    match source.source_kind {
        MarketplaceSourceKind::BuiltinEmbedded => Ok(embedded_source_dir(source.id.as_str())?),
        MarketplaceSourceKind::BuiltinGithub | MarketplaceSourceKind::UserGithub => {
            let repo_url = source.repo_url.as_deref().ok_or("missing repo_url")?;
            let (owner_repo, _) = normalize_github_source(repo_url)?;
            let target = source_cache_dir(cache_dir, tmp_name);
            let url = format!("https://github.com/{}.git", owner_repo);
            tokio::fs::create_dir_all(cache_dir.join("marketplaces"))
                .await
                .map_err(|e| format!("mkdir marketplaces: {}", e))?;
            if target.exists() {
                let repo = git2::Repository::open(&target)
                    .map_err(|e| format!("open repo {:?}: {}", target, e))?;
                let mut remote = repo
                    .find_remote("origin")
                    .map_err(|e| format!("find remote: {}", e))?;
                remote
                    .fetch(
                        &["HEAD:refs/heads/main", "HEAD:refs/heads/master"],
                        None,
                        None,
                    )
                    .or_else(|_| remote.fetch(&["HEAD"], None, None))
                    .map_err(|e| format!("fetch: {}", e))?;
                drop(remote);
                let fetch_head = repo
                    .find_reference("FETCH_HEAD")
                    .or_else(|_| repo.find_reference("refs/heads/main"))
                    .or_else(|_| repo.find_reference("refs/heads/master"))
                    .map_err(|e| format!("resolve ref: {}", e))?;
                let target_obj = fetch_head
                    .peel_to_commit()
                    .map_err(|e| format!("peel: {}", e))?;
                repo.reset(target_obj.as_object(), git2::ResetType::Hard, None)
                    .map_err(|e| format!("reset: {}", e))?;
            } else {
                git2::Repository::clone(&url, &target)
                    .map_err(|e| format!("clone {}: {}", url, e))?;
            }
            Ok(target)
        }
    }
}

async fn ensure_source_ready(
    cache_dir: &Path,
    source: &ExtensionsMarketplaceSource,
) -> Result<PathBuf, String> {
    match source.source_kind {
        MarketplaceSourceKind::BuiltinEmbedded => embedded_source_dir(source.id.as_str()),
        MarketplaceSourceKind::BuiltinGithub | MarketplaceSourceKind::UserGithub => {
            let Some(repo_url) = source.repo_url.as_deref() else {
                return Err("missing repo_url".to_string());
            };
            if is_local_source(repo_url) {
                return Ok(PathBuf::from(repo_url));
            }
            let final_dir = source_cache_dir(cache_dir, &source.id);
            if final_dir.exists() {
                return Ok(final_dir);
            }
            let tmp_name = format!("tmp_marketplace_{}", uuid::Uuid::new_v4().simple());
            let tmp_dir = fetch_source_to_cache(source, cache_dir, &tmp_name).await?;
            if matches!(
                source.source_kind,
                MarketplaceSourceKind::BuiltinGithub | MarketplaceSourceKind::UserGithub
            ) {
                let from = source_cache_dir(cache_dir, &tmp_name);
                if from.exists() && from != final_dir {
                    if final_dir.exists() {
                        tokio::fs::remove_dir_all(&final_dir)
                            .await
                            .map_err(|e| format!("remove old cache: {}", e))?;
                    }
                    tokio::fs::rename(&from, &final_dir)
                        .await
                        .map_err(|e| format!("rename marketplace dir: {}", e))?;
                }
                Ok(final_dir)
            } else {
                Ok(tmp_dir)
            }
        }
    }
}

pub(super) fn embedded_source_dir(id: &str) -> Result<PathBuf, String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("yaml_configs")
        .join("marketplace");
    let dir = match id {
        "refact-starter-skills" => root.join("skills"),
        "refact-starter-commands" => root.join("commands"),
        "refact-starter-subagents" => root.join("subagents"),
        _ => return Err(format!("unknown embedded source '{}'", id)),
    };
    Ok(dir)
}

fn parse_manifest(content: &str) -> Result<ExtensionsMarketplaceManifest, String> {
    serde_json::from_str::<ExtensionsMarketplaceManifest>(content)
        .map_err(|e| format!("parse marketplace manifest: {}", e))
}

async fn load_manifest(dir: &Path) -> Result<ExtensionsMarketplaceManifest, String> {
    use refact_skills::pack_source::{read_source_text, SourceError};
    match read_source_text(dir, ".refact-marketplace/marketplace.json", 1024 * 1024).await {
        Ok(content) => return parse_manifest(&content),
        Err(SourceError::NotFound) => {}
        Err(error) => return Err(error.to_string()),
    }
    let content = read_source_text(dir, "marketplace.json", 1024 * 1024)
        .await
        .map_err(|error| error.to_string())?;
    if let Ok(manifest) = parse_manifest(&content) {
        return Ok(manifest);
    }
    let plugin_market = crate::ext::plugins::parse_marketplace_json(&content)?;
    Ok(ExtensionsMarketplaceManifest {
        name: plugin_market.name,
        owner: plugin_market.owner.map(|o| ExtensionsMarketplaceOwner {
            name: o.name,
        }),
        ..Default::default()
    })
}

fn relative_path_is_safe(path: &Path) -> Result<(), String> {
    for component in path.components() {
        match component {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("unsafe marketplace path: {}", path.display()));
            }
            _ => {}
        }
    }
    if path.is_absolute() {
        return Err(format!("unsafe marketplace path: {}", path.display()));
    }
    Ok(())
}

fn resolve_repo_path(repo_dir: &Path, relative: &str) -> Result<PathBuf, String> {
    let trimmed = relative.trim_start_matches("./");
    let rel = Path::new(trimmed);
    relative_path_is_safe(rel)?;
    let joined = repo_dir.join(rel);
    match std::fs::symlink_metadata(&joined) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "marketplace source is a symlink (not allowed): {:?}",
                joined
            ));
        }
        Err(e) => {
            return Err(format!(
                "cannot stat marketplace source {:?}: {}",
                joined, e
            ))
        }
        _ => {}
    }
    let repo_canon = std::fs::canonicalize(repo_dir)
        .map(|path| dunce::simplified(&path).to_path_buf())
        .map_err(|e| format!("canonicalize repo {:?}: {}", repo_dir, e))?;
    let joined_canon = std::fs::canonicalize(&joined)
        .map(|path| dunce::simplified(&path).to_path_buf())
        .map_err(|e| format!("canonicalize marketplace source {:?}: {}", joined, e))?;
    if !joined_canon.starts_with(&repo_canon) {
        return Err(format!(
            "marketplace source escapes repo directory: {:?}",
            joined_canon
        ));
    }
    Ok(joined)
}

async fn scan_skill_items(
    repo_dir: &Path,
    source: &ExtensionsMarketplaceSource,
) -> Result<Vec<MarketplaceItem>, String> {
    let mut roots = vec![repo_dir.to_path_buf()];
    for rel in ["skills", ".claude/skills"] {
        let dir = repo_dir.join(rel);
        if dir.exists() {
            roots.push(dir);
        }
    }
    roots.extend(
        plugin_source_dirs(repo_dir)
            .await
            .into_iter()
            .map(|dir| dir.join("skills")),
    );
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    // Support single-skill repos that place SKILL.md directly at the repo root.
    if let Ok(content) = refact_skills::pack_source::read_source_text(
        repo_dir,
        "SKILL.md",
        refact_skills::MAX_SKILL_BYTES,
    )
    .await
    {
        seen.insert(String::new());
        let (fm, body) = parse_frontmatter_and_body(&content);
        let name = yaml_str(&fm, "name");
        if !name.is_empty() {
            out.push(MarketplaceItem {
                id: name.clone(),
                name,
                description: yaml_str(&fm, "description"),
                tags: yaml_str_list(&fm, "tags"),
                publisher: source.label.clone(),
                homepage: source.repo_url.clone(),
                kind: MarketplaceKind::Skill,
                source_id: source.id.clone(),
                source_label: source.label.clone(),
                path: String::new(),
                installed_scopes: Vec::new(),
                body_preview: make_body_preview(&body),
                params: yaml_params(&fm),
            });
        }
    }
    let canonical = dunce::canonicalize(repo_dir).map_err(|_| "Marketplace source not found")?;
    let mut scanned = 0;
    for root in roots.into_iter().take(128) {
        let Ok(relative) = root.strip_prefix(repo_dir) else {
            continue;
        };
        if !dunce::canonicalize(&root).is_ok_and(|path| path == canonical.join(relative)) {
            continue;
        }
        let mut entries = match tokio::fs::read_dir(&root).await {
            Ok(v) => v,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            scanned += 1;
            if scanned > 4096 {
                return Err("Marketplace skill index exceeds the entry limit".into());
            }
            let path = entry.path();
            if !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.exists() {
                continue;
            }
            let rel = path
                .strip_prefix(repo_dir)
                .map_err(|e| format!("strip prefix: {}", e))?
                .to_string_lossy()
                .to_string();
            if !seen.insert(rel.clone()) {
                continue;
            }
            let content = match refact_skills::pack_source::read_source_text(
                repo_dir,
                &format!("{rel}/SKILL.md"),
                refact_skills::MAX_SKILL_BYTES,
            )
            .await
            {
                Ok(v) => v,
                Err(_) => continue,
            };
            let (fm, body) = parse_frontmatter_and_body(&content);
            let name = yaml_str(&fm, "name");
            if name.is_empty() {
                continue;
            }
            out.push(MarketplaceItem {
                id: name.clone(),
                name,
                description: yaml_str(&fm, "description"),
                tags: yaml_str_list(&fm, "tags"),
                publisher: source.label.clone(),
                homepage: source.repo_url.clone(),
                kind: MarketplaceKind::Skill,
                source_id: source.id.clone(),
                source_label: source.label.clone(),
                path: rel,
                installed_scopes: Vec::new(),
                body_preview: make_body_preview(&body),
                params: yaml_params(&fm),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.id == b.id);
    Ok(out)
}

async fn scan_command_items(
    repo_dir: &Path,
    source: &ExtensionsMarketplaceSource,
) -> Result<Vec<MarketplaceItem>, String> {
    let mut dirs = Vec::new();
    for sub in ["commands", ".refact/commands", ".claude/commands"] {
        let dir = repo_dir.join(sub);
        if dir.exists() {
            dirs.push(dir);
        }
    }
    dirs.extend(
        plugin_source_dirs(repo_dir)
            .await
            .into_iter()
            .map(|dir| dir.join("commands")),
    );
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(mut entries) = tokio::fs::read_dir(repo_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let (fm, body) = parse_frontmatter_and_body(&content);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if stem.is_empty() {
                continue;
            }
            let rel = path
                .strip_prefix(repo_dir)
                .map_err(|e| format!("strip prefix: {}", e))?
                .to_string_lossy()
                .to_string();
            if !seen.insert(rel.clone()) {
                continue;
            }
            out.push(MarketplaceItem {
                id: stem.clone(),
                name: stem,
                description: yaml_str(&fm, "description"),
                tags: yaml_str_list(&fm, "tags"),
                publisher: source.label.clone(),
                homepage: source.repo_url.clone(),
                kind: MarketplaceKind::Command,
                source_id: source.id.clone(),
                source_label: source.label.clone(),
                path: rel,
                installed_scopes: Vec::new(),
                body_preview: make_body_preview(&body),
                params: yaml_params(&fm),
            });
        }
    }
    for dir in dirs {
        if !dir.exists() {
            continue;
        }
        let files = collect_md_files_recursive(&dir).await;
        for path in files {
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let (fm, body) = parse_frontmatter_and_body(&content);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if stem.is_empty() {
                continue;
            }
            let rel = path
                .strip_prefix(repo_dir)
                .map_err(|e| format!("strip prefix: {}", e))?
                .to_string_lossy()
                .to_string();
            if !seen.insert(rel.clone()) {
                continue;
            }
            out.push(MarketplaceItem {
                id: stem.clone(),
                name: stem,
                description: yaml_str(&fm, "description"),
                tags: yaml_str_list(&fm, "tags"),
                publisher: source.label.clone(),
                homepage: source.repo_url.clone(),
                kind: MarketplaceKind::Command,
                source_id: source.id.clone(),
                source_label: source.label.clone(),
                path: rel,
                installed_scopes: Vec::new(),
                body_preview: make_body_preview(&body),
                params: yaml_params(&fm),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.id == b.id);
    Ok(out)
}

async fn scan_subagent_items(
    repo_dir: &Path,
    source: &ExtensionsMarketplaceSource,
) -> Result<Vec<MarketplaceItem>, String> {
    let mut out = Vec::new();
    let mut seen_paths = HashSet::new();

    for sub in ["subagents", ".refact/subagents"] {
        let dir = repo_dir.join(sub);
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(v) => v,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let cfg = match serde_yaml::from_str::<
                crate::yaml_configs::customization_types::SubagentConfig,
            >(&content)
            {
                Ok(v) => v,
                Err(_) => continue,
            };
            if cfg.id.is_empty() {
                continue;
            }
            let rel = path
                .strip_prefix(repo_dir)
                .map_err(|e| format!("strip prefix: {}", e))?
                .to_string_lossy()
                .to_string();
            if !seen_paths.insert(rel.clone()) {
                continue;
            }
            out.push(MarketplaceItem {
                id: cfg.id.clone(),
                name: if cfg.title.is_empty() {
                    cfg.id.clone()
                } else {
                    cfg.title
                },
                description: cfg.description,
                tags: Vec::new(),
                publisher: source.label.clone(),
                homepage: source.repo_url.clone(),
                kind: MarketplaceKind::Subagent,
                source_id: source.id.clone(),
                source_label: source.label.clone(),
                path: rel,
                installed_scopes: Vec::new(),
                body_preview: None,
                params: Vec::new(),
            });
        }
    }

    let plugin_dirs = plugin_source_dirs(repo_dir).await;
    let mut markdown_roots = vec![
        repo_dir.join("agents"),
        repo_dir.join(".claude").join("agents"),
    ];
    for dir in &plugin_dirs {
        markdown_roots.push(dir.clone());
        markdown_roots.push(dir.join("agents"));
        markdown_roots.push(dir.join(".claude").join("agents"));
    }
    for dir in markdown_roots {
        if !dir.exists() {
            continue;
        }
        let files = collect_md_files_recursive(&dir).await;
        for path in files {
            let rel = path
                .strip_prefix(repo_dir)
                .map_err(|e| format!("strip prefix: {}", e))?
                .to_string_lossy()
                .to_string();
            if !seen_paths.insert(rel.clone()) {
                continue;
            }
            let content = match tokio::fs::read_to_string(&path).await {
                Ok(v) => v,
                Err(_) => continue,
            };
            let (fm, body) = parse_frontmatter_and_body(&content);
            let name = yaml_str(&fm, "name");
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let id = if name.is_empty() {
                stem.clone()
            } else {
                sanitize_subagent_id(&name)
            };
            if id.is_empty() {
                continue;
            }
            let title = if name.is_empty() { stem.clone() } else { name };
            out.push(MarketplaceItem {
                id,
                name: title,
                description: yaml_str(&fm, "description"),
                tags: yaml_str_list(&fm, "tags"),
                publisher: source.label.clone(),
                homepage: source.repo_url.clone(),
                kind: MarketplaceKind::Subagent,
                source_id: source.id.clone(),
                source_label: source.label.clone(),
                path: rel,
                installed_scopes: Vec::new(),
                body_preview: make_body_preview(&body),
                params: yaml_params(&fm),
            });
        }
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.id == b.id);
    Ok(out)
}

fn sanitize_subagent_id(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        let mapped = if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' {
            Some(ch)
        } else if ch.is_ascii_uppercase() {
            Some(ch.to_ascii_lowercase())
        } else if ch.is_ascii_whitespace() || ch == '/' || ch == '.' {
            Some('-')
        } else {
            None
        };
        let Some(ch) = mapped else {
            continue;
        };
        if ch == '-' {
            if out.is_empty() || prev_dash {
                continue;
            }
            prev_dash = true;
            out.push(ch);
            continue;
        }
        prev_dash = false;
        out.push(ch);
    }
    out.trim_matches('-').to_string()
}

fn map_external_tools_to_refact(input: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tool in input {
        let mapped = match tool.to_ascii_lowercase().as_str() {
            "read" => Some("cat"),
            "glob" => Some("search_pattern"),
            "grep" => Some("search_pattern"),
            "bash" => Some("shell"),
            "write" | "edit" | "multiedit" => Some("apply_patch"),
            _ => None,
        };
        if let Some(name) = mapped {
            if seen.insert(name.to_string()) {
                out.push(name.to_string());
            }
        }
    }
    out
}

async fn plugin_source_dirs(repo_dir: &Path) -> Vec<PathBuf> {
    use refact_skills::pack_source::{read_source_text, SourceError};
    let content =
        match read_source_text(repo_dir, ".claude-plugin/marketplace.json", 1024 * 1024).await {
            Err(SourceError::NotFound) => {
                read_source_text(repo_dir, "marketplace.json", 1024 * 1024).await
            }
            other => other,
        };
    let Some(market) = content
        .ok()
        .and_then(|body| crate::ext::plugins::parse_marketplace_json(&body).ok())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for plugin in market.plugins.into_iter().take(128) {
        let Some(src) = plugin.source.as_str() else {
            continue;
        };
        let Ok(path) = resolve_repo_path(repo_dir, src) else {
            continue;
        };
        if !path.is_dir() {
            continue;
        }
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

fn convert_markdown_subagent_to_yaml(item_id: &str, content: &str) -> Result<String, String> {
    let (fm, body) = parse_frontmatter_and_body(content);
    let title = yaml_str(&fm, "name");
    let description = yaml_str(&fm, "description");
    let tools = map_external_tools_to_refact(yaml_str_list(&fm, "tools"));
    let expose_as_tool = !tools.is_empty();
    let mut yaml = String::new();
    yaml.push_str("schema_version: 1\n");
    yaml.push_str(&format!("id: {}\n", item_id));
    yaml.push_str(&format!(
        "title: {}\n",
        serde_json::to_string(&if title.is_empty() {
            item_id.to_string()
        } else {
            title
        })
        .map_err(|e| e.to_string())?
    ));
    yaml.push_str(&format!(
        "description: {}\n",
        serde_json::to_string(&description).map_err(|e| e.to_string())?
    ));
    yaml.push_str("specific: false\n");
    yaml.push_str(&format!(
        "expose_as_tool: {}\n",
        if expose_as_tool { "true" } else { "false" }
    ));
    yaml.push_str("has_code: false\n");
    if expose_as_tool {
        yaml.push_str("tool:\n");
        yaml.push_str(&format!(
            "  description: {}\n",
            serde_json::to_string(&if description.is_empty() {
                format!("Run {}", item_id)
            } else {
                description.clone()
            })
            .map_err(|e| e.to_string())?
        ));
        yaml.push_str("  agentic: true\n");
        yaml.push_str("  allow_parallel: true\n");
        yaml.push_str("  parameters:\n");
        yaml.push_str("    - name: task\n");
        yaml.push_str("      type: string\n");
        yaml.push_str("      description: Task description for the subagent\n");
        yaml.push_str("  required:\n");
        yaml.push_str("    - task\n");
    }
    yaml.push_str("subchat:\n");
    yaml.push_str("  stateful: false\n");
    yaml.push_str("  model_type: default\n");
    yaml.push_str("  max_steps: 10\n");
    yaml.push_str("messages:\n");
    yaml.push_str(&format!(
        "  system_prompt: |\n{}",
        indent_multiline(body.trim(), 4)
    ));
    yaml.push('\n');
    if expose_as_tool {
        yaml.push_str("  user_template: |\n");
        yaml.push_str("    {{task}}\n");
    }
    if !tools.is_empty() {
        yaml.push_str("tools:\n");
        for tool in tools {
            yaml.push_str(&format!("  - {}\n", tool));
        }
    }
    Ok(yaml)
}

fn indent_multiline(input: &str, spaces: usize) -> String {
    let indent = " ".repeat(spaces);
    if input.is_empty() {
        return format!("{}", indent);
    }
    input
        .lines()
        .map(|line| format!("{}{}", indent, line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn manifest_items_to_marketplace_items(
    source: &ExtensionsMarketplaceSource,
    kind: MarketplaceKind,
    entries: Vec<MarketplaceManifestItem>,
) -> Vec<MarketplaceItem> {
    entries
        .into_iter()
        .map(|entry| MarketplaceItem {
            id: entry.id.clone(),
            name: if entry.name.is_empty() {
                entry.id.clone()
            } else {
                entry.name
            },
            description: entry.description,
            tags: entry.tags,
            publisher: if entry.publisher.is_empty() {
                source.label.clone()
            } else {
                entry.publisher
            },
            homepage: entry.homepage.or_else(|| source.repo_url.clone()),
            kind,
            source_id: source.id.clone(),
            source_label: source.label.clone(),
            path: entry.path,
            installed_scopes: Vec::new(),
            body_preview: None,
            params: entry.params,
        })
        .collect()
}

pub(super) async fn load_items_for_source(
    repo_dir: &Path,
    source: &ExtensionsMarketplaceSource,
    kind: MarketplaceKind,
) -> Result<Vec<MarketplaceItem>, String> {
    match source.parser_mode {
        MarketplaceParserMode::Manifest => match load_manifest(repo_dir).await {
            Ok(manifest) => Ok(match kind {
                MarketplaceKind::Skill => {
                    let items = manifest_items_to_marketplace_items(source, kind, manifest.skills);
                    if items.is_empty() {
                        scan_skill_items(repo_dir, source).await?
                    } else {
                        items
                    }
                }
                MarketplaceKind::Command => {
                    let items =
                        manifest_items_to_marketplace_items(source, kind, manifest.commands);
                    if items.is_empty() {
                        scan_command_items(repo_dir, source).await?
                    } else {
                        items
                    }
                }
                MarketplaceKind::Subagent => {
                    let items =
                        manifest_items_to_marketplace_items(source, kind, manifest.subagents);
                    if items.is_empty() {
                        scan_subagent_items(repo_dir, source).await?
                    } else {
                        items
                    }
                }
            }),
            Err(err) => match kind {
                MarketplaceKind::Skill => scan_skill_items(repo_dir, source).await.or(Err(err)),
                MarketplaceKind::Command => scan_command_items(repo_dir, source).await.or(Err(err)),
                MarketplaceKind::Subagent => {
                    scan_subagent_items(repo_dir, source).await.or(Err(err))
                }
            },
        },
        MarketplaceParserMode::Scan | MarketplaceParserMode::Overlay => match kind {
            MarketplaceKind::Skill => scan_skill_items(repo_dir, source).await,
            MarketplaceKind::Command => scan_command_items(repo_dir, source).await,
            MarketplaceKind::Subagent => scan_subagent_items(repo_dir, source).await,
        },
    }
}

fn source_to_listed(
    source: &ExtensionsMarketplaceSource,
    item_count: u32,
    error: Option<String>,
) -> ListedMarketplaceSource {
    ListedMarketplaceSource {
        id: source.id.clone(),
        label: source.label.clone(),
        description: source.description.clone(),
        enabled: source.enabled,
        builtin: source.builtin,
        removable: source.removable,
        source_kind: source.source_kind.clone(),
        repo_url: source.repo_url.clone(),
        supported_kinds: source.supported_kinds.clone(),
        parser_mode: source.parser_mode.clone(),
        last_sync_at: source.last_sync_at.clone(),
        error,
        item_count,
    }
}

pub async fn list_marketplace_items(
    app: AppState,
    kind: MarketplaceKind,
) -> Result<(Vec<MarketplaceItem>, Vec<ListedMarketplaceSource>), String> {
    let config_dir = app.paths.config_dir.clone();
    let cache_dir = app.paths.cache_dir.clone();
    let sources = load_all_sources(&config_dir).await?;
    let installed = installed_scopes_by_kind(app.clone(), kind).await?;

    let relevant: Vec<ExtensionsMarketplaceSource> = sources
        .into_iter()
        .filter(|s| s.supported_kinds.contains(&kind))
        .collect();

    // Load all enabled sources concurrently instead of sequentially.
    let load_results =
        futures::future::join_all(relevant.iter().filter(|s| s.enabled).map(|source| {
            let cache_dir = cache_dir.clone();
            let source = source.clone();
            async move {
                let result = async {
                    let repo_dir = ensure_source_ready(&cache_dir, &source).await?;
                    load_items_for_source(&repo_dir, &source, kind).await
                }
                .await;
                (source, result)
            }
        }))
        .await;

    let mut items: Vec<MarketplaceItem> = Vec::new();
    let mut listed_sources: Vec<ListedMarketplaceSource> = Vec::new();

    for source in relevant.iter().filter(|s| !s.enabled) {
        listed_sources.push(source_to_listed(source, 0, source.error.clone()));
    }

    for (source, result) in load_results {
        match result {
            Ok(source_items) => {
                let count = source_items.len() as u32;
                listed_sources.push(source_to_listed(&source, count, None));
                items.extend(source_items);
            }
            Err(e) => {
                listed_sources.push(source_to_listed(&source, 0, Some(e)));
            }
        }
    }

    for item in &mut items {
        if let Some(scopes) = installed.get(&item.id) {
            item.installed_scopes = scopes.clone();
        }
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((items, listed_sources))
}

pub async fn installed_skill_scopes(
    app: &AppState,
    scope: Option<&crate::worktrees::scope::ExecutionScope>,
) -> HashMap<String, Vec<String>> {
    use crate::ext::config_dirs::{get_skill_roots, CommandSource};
    let roots = get_skill_roots(app.clone(), scope).await;
    crate::ext::skills::resolve_skills(&roots)
        .await
        .indices()
        .into_iter()
        .filter_map(|item| {
            let scope = match item.source {
                CommandSource::GlobalClaude
                | CommandSource::GlobalRefact
                | CommandSource::GlobalAgents => "global",
                CommandSource::ProjectClaude(_)
                | CommandSource::ProjectRefact(_)
                | CommandSource::ProjectAgents(_) => "local",
                CommandSource::BuiltinRefact | CommandSource::LentByEditor(_) => return None,
                CommandSource::InstalledPlugin(_) => "plugin",
                CommandSource::AdditionalSkills {
                    project, ..
                } => {
                    if project.is_some() {
                        "local"
                    } else {
                        "global"
                    }
                }
            };
            Some((item.name, vec![scope.to_string()]))
        })
        .collect()
}

pub async fn installed_scopes_by_kind(
    app: AppState,
    kind: MarketplaceKind,
) -> Result<HashMap<String, Vec<String>>, String> {
    use crate::ext::config_dirs::get_ext_dirs;
    let ext_dirs = get_ext_dirs(app.clone()).await;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    match kind {
        MarketplaceKind::Skill => return Ok(installed_skill_scopes(&app, None).await),
        MarketplaceKind::Command => {
            for item in crate::ext::slash_commands::load_slash_commands(&ext_dirs).await {
                let scope = match item.source {
                    crate::ext::config_dirs::CommandSource::GlobalClaude
                    | crate::ext::config_dirs::CommandSource::GlobalRefact
                    | crate::ext::config_dirs::CommandSource::GlobalAgents => "global",
                    crate::ext::config_dirs::CommandSource::ProjectClaude(_)
                    | crate::ext::config_dirs::CommandSource::ProjectRefact(_)
                    | crate::ext::config_dirs::CommandSource::ProjectAgents(_) => "local",
                    crate::ext::config_dirs::CommandSource::BuiltinRefact
                    | crate::ext::config_dirs::CommandSource::LentByEditor(_) => continue, // Not installed.
                    crate::ext::config_dirs::CommandSource::InstalledPlugin(_) => "plugin",
                    crate::ext::config_dirs::CommandSource::AdditionalSkills {
                        project, ..
                    } => {
                        if project.is_some() {
                            "local"
                        } else {
                            "global"
                        }
                    }
                };
                map.entry(item.name).or_default().push(scope.to_string());
            }
        }
        MarketplaceKind::Subagent => {
            let config_dir = app.paths.config_dir.clone();
            let locals = get_project_dirs(app.gcx.clone()).await;
            if let Some(registry) =
                crate::yaml_configs::customization_registry::get_project_registry(app.gcx.clone())
                    .await
            {
                for (id, _cfg) in registry.subagents {
                    let global_path = config_dir.join("subagents").join(format!("{}.yaml", id));
                    if global_path.exists() {
                        map.entry(id.clone())
                            .or_default()
                            .push("global".to_string());
                    }
                    if locals.iter().any(|root| {
                        root.join(".refact")
                            .join("subagents")
                            .join(format!("{}.yaml", id))
                            .exists()
                    }) {
                        map.entry(id).or_default().push("local".to_string());
                    }
                }
            }
        }
    }
    for scopes in map.values_mut() {
        scopes.sort();
        scopes.dedup();
    }
    Ok(map)
}

pub async fn resolve_marketplace_item(
    app: AppState,
    kind: MarketplaceKind,
    source_id: &str,
    item_id: &str,
) -> Result<ResolvedMarketplaceItem, String> {
    let config_dir = app.paths.config_dir.clone();
    let cache_dir = app.paths.cache_dir.clone();
    let sources = load_all_sources(&config_dir).await?;
    let source = sources
        .into_iter()
        .find(|s| s.id == source_id)
        .ok_or_else(|| format!("source '{}' not found", source_id))?;
    let repo_dir = ensure_source_ready(&cache_dir, &source).await?;
    let items = load_items_for_source(&repo_dir, &source, kind).await?;
    let item = items.into_iter().find(|i| i.id == item_id).ok_or_else(|| {
        format!(
            "{} '{}' not found in source '{}'",
            kind.as_str(),
            item_id,
            source_id
        )
    })?;
    let abs_path = resolve_repo_path(&repo_dir, &item.path)?;
    Ok(ResolvedMarketplaceItem {
        item,
        abs_path,
    })
}

async fn resolve_scope_dir(app: AppState, scope: &str) -> Result<(PathBuf, String), String> {
    let config_dir = app.paths.config_dir.clone();
    let project_root = get_project_dirs(app.gcx.clone()).await.into_iter().next();
    match scope {
        "global" => Ok((config_dir, "global".to_string())),
        "local" => match project_root {
            Some(root) => Ok((root.join(".refact"), "local".to_string())),
            None => Err("no project root for local scope".to_string()),
        },
        other => Err(format!(
            "invalid scope: '{}'; expected 'global' or 'local'",
            other
        )),
    }
}

pub async fn install_marketplace_item(
    app: AppState,
    kind: MarketplaceKind,
    req: InstallMarketplaceItemRequest,
) -> Result<InstallMarketplaceItemResponse, String> {
    if kind == MarketplaceKind::Skill {
        return Err(
            "Review and approve this skill in the Skills Marketplace before installing".into(),
        );
    }
    let ResolvedMarketplaceItem {
        item,
        abs_path,
    } = resolve_marketplace_item(app.clone(), kind, &req.source_id, &req.item_id).await?;
    let (base_dir, scope_name) = resolve_scope_dir(app.clone(), &req.scope).await?;

    let (target, file_path) = match kind {
        MarketplaceKind::Skill => {
            let dir = base_dir.join("skills").join(&item.name);
            let file = dir.join("SKILL.md");
            (dir, file)
        }
        MarketplaceKind::Command => {
            let file = base_dir.join("commands").join(format!("{}.md", item.name));
            (file.clone(), file)
        }
        MarketplaceKind::Subagent => {
            let file = base_dir.join("subagents").join(format!("{}.yaml", item.id));
            (file.clone(), file)
        }
    };

    // Validate params against the declared schema before any destructive action.
    {
        let declared: HashMap<&str, &MarketplaceItemParam> =
            item.params.iter().map(|p| (p.name.as_str(), p)).collect();
        for key in req.params.keys() {
            if !declared.contains_key(key.as_str()) {
                return Err(format!(
                    "unknown parameter '{}'; declared params: [{}]",
                    key,
                    item.params
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        for param in &item.params {
            if param.required {
                let val = req
                    .params
                    .get(&param.name)
                    .map(|s| s.as_str())
                    .unwrap_or("");
                if val.is_empty() {
                    return Err(format!(
                        "required parameter '{}' is missing or empty",
                        param.name
                    ));
                }
            }
        }
    }

    // Conflict check without any deletion yet.
    if target.exists() && !req.overwrite {
        return Err(format!("destination already exists: {}", target.display()));
    }

    if let Some(parent) = target.parent().filter(|_| kind != MarketplaceKind::Skill) {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("mkdir {:?}: {}", parent, e))?;
    }

    match kind {
        MarketplaceKind::Skill => unreachable!("skill installations require a staged review"),
        MarketplaceKind::Command => {
            let temp = target.with_extension("installing");
            let meta = tokio::fs::metadata(&abs_path)
                .await
                .map_err(|e| format!("metadata {:?}: {}", abs_path, e))?;
            if meta.len() > MARKETPLACE_SIZE_LIMIT {
                return Err("Marketplace item exceeds 50MB size limit".to_string());
            }
            tokio::fs::copy(&abs_path, &temp)
                .await
                .map_err(|e| format!("copy {:?}: {}", abs_path, e))?;
            // Apply substitutions to temp, not target.
            if !req.params.is_empty() {
                if let Ok(content) = tokio::fs::read_to_string(&temp).await {
                    let substituted = substitute_params(&content, &req.params);
                    if substituted != content {
                        tokio::fs::write(&temp, &substituted)
                            .await
                            .map_err(|e| format!("write {:?}: {}", temp, e))?;
                    }
                }
            }
            // rename() replaces the target atomically on Unix/Windows.
            tokio::fs::rename(&temp, &target)
                .await
                .map_err(|e| format!("rename install file: {}", e))?;
        }
        MarketplaceKind::Subagent => {
            let temp = target.with_extension("installing");
            let content = tokio::fs::read_to_string(&abs_path)
                .await
                .map_err(|e| format!("read {:?}: {}", abs_path, e))?;
            let converted = if abs_path.extension().and_then(|e| e.to_str()) == Some("yaml") {
                content
            } else {
                convert_markdown_subagent_to_yaml(&item.id, &content)?
            };
            let final_content = if req.params.is_empty() {
                converted
            } else {
                let substituted = substitute_params(&converted, &req.params);
                // Validate that param substitution did not corrupt the YAML.
                serde_yaml::from_str::<serde_yaml::Value>(&substituted)
                    .map_err(|e| format!("parameter substitution produced invalid YAML: {}", e))?;
                substituted
            };
            let byte_len = final_content.as_bytes().len() as u64;
            if byte_len > MARKETPLACE_SIZE_LIMIT {
                return Err("Marketplace item exceeds 50MB size limit".to_string());
            }
            tokio::fs::write(&temp, final_content)
                .await
                .map_err(|e| format!("write {:?}: {}", temp, e))?;
            tokio::fs::rename(&temp, &target)
                .await
                .map_err(|e| format!("rename install file: {}", e))?;
            crate::yaml_configs::customization_registry::invalidate_all_registry_caches(
                app.gcx.clone(),
            )
            .await;
        }
    }

    app.integrations
        .ext_cache_generation
        .fetch_add(1, Ordering::Relaxed);
    invalidate_slash_cache().await;

    Ok(InstallMarketplaceItemResponse {
        installed: true,
        scope: scope_name,
        file_path: file_path.display().to_string(),
        item_id: item.id,
        name: item.name,
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum StageSkillRequest {
    Source {
        source: String,
        git_ref: Option<String>,
        path: Option<String>,
        candidate_id: Option<String>,
        scope: String,
        #[serde(default)]
        allow_network: bool,
        #[serde(default)]
        update: bool,
    },
    Marketplace(InstallMarketplaceItemRequest),
}

#[derive(Serialize)]
pub struct StageSkillResponse {
    pub stage_id: uuid::Uuid,
    pub review: super::skill_review::SnapshotReview,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveSkillRequest {
    pub stage_id: uuid::Uuid,
    pub digest: String,
}

/// The review endpoint only reads the selected source and destination. In particular it does
/// not create the install root, refresh a marketplace checkout, or run any prerequisite.
pub async fn stage_skill(
    app: AppState,
    req: StageSkillRequest,
) -> Result<StageSkillResponse, String> {
    use super::skill_sources;
    let project = get_project_dirs(app.gcx.clone())
        .await
        .into_iter()
        .next()
        .unwrap_or_default();
    let (resolved, candidate_id, scope, params, update) = match req {
        StageSkillRequest::Source {
            source,
            git_ref,
            path,
            candidate_id,
            scope,
            allow_network,
            update,
        } => (
            skill_sources::resolve_request(&app, &project, source, git_ref, path, allow_network)
                .await?,
            candidate_id,
            scope,
            HashMap::new(),
            update,
        ),
        StageSkillRequest::Marketplace(req) => {
            let source = refact_skills::pack_source::marketplace_id(&req.source_id, &req.item_id);
            let resolved =
                skill_sources::resolve_request(&app, &project, source, None, None, false).await?;
            (resolved, None, req.scope, req.params, req.overwrite)
        }
    };
    let pack = refact_skills::pack_source::select(resolved.packs, candidate_id.as_deref())
        .map_err(|e| e.to_string())?;
    let id = resolved
        .install_origin
        .marketplace_item
        .as_ref()
        .map(|item| item.id.clone())
        .unwrap_or_else(|| pack.metadata.candidate_id.clone());
    let (stage, review) = prepare_resolved_install(
        &app,
        &project,
        &scope,
        id,
        params,
        update,
        resolved.install_origin,
        pack,
    )
    .await?;
    let stage_id = app.integrations.skill_review_stages.put(stage)?;
    Ok(StageSkillResponse {
        stage_id,
        review,
    })
}

/// Stage selected immutable bytes, not a URL. Shared with Code Mode and temporary promotion.
pub async fn prepare_resolved_install(
    app: &AppState,
    project: &Path,
    scope: &str,
    item_id: String,
    params: HashMap<String, String>,
    replace: bool,
    origin: super::skill_sources::InstallOrigin,
    mut pack: refact_skills::pack_source::ResolvedPack,
) -> Result<
    (
        super::skill_review::StagedInstall,
        super::skill_review::SnapshotReview,
    ),
    String,
> {
    use super::skill_review;
    // Use the same checkout for source and destination, even if the UI switches roots mid-request.
    let base = skill_install_base(app, project, scope)?;
    let public_preview = params.is_empty() && origin.public_preview;
    let receipt_source = origin.provenance(&pack)?;
    if !cfg!(unix) && !pack.executable.is_empty() {
        return Err("This host cannot preserve the staged executable file modes".into());
    }
    if let Some(item) = &origin.marketplace_item {
        if pack.metadata.name != item.name {
            return Err("Marketplace metadata name does not match the skill pack".into());
        }
        if params
            .keys()
            .any(|name| !item.params.iter().any(|param| &param.name == name))
            || item
                .params
                .iter()
                .any(|param| param.required && params.get(&param.name).is_none_or(String::is_empty))
        {
            return Err("Invalid or missing marketplace parameters; use the Skills Marketplace to provide required values".into());
        }
    } else if !params.is_empty() {
        return Err("This source does not declare marketplace parameters".into());
    }
    if !params.is_empty() {
        let requirements =
            refact_skills::pack_source::staged_requirements(&pack.skill.raw_content)?;
        let hooks = refact_skills::pack_source::staged_inline_hooks(&pack.skill.raw_content)?;
        let mut total = 0;
        for (path, bytes) in &mut pack.files {
            if matches!(
                Path::new(path).extension().and_then(|e| e.to_str()),
                Some("md" | "yaml" | "yml")
            ) {
                if let Ok(text) = std::str::from_utf8(bytes) {
                    *bytes = substitute_skill_params(text, &params)?.into_bytes();
                }
            }
            total += bytes.len();
            if total > refact_skills::staged_review::MAX_SNAPSHOT_BYTES {
                return Err("Personalized skill exceeds staging limits".into());
            }
        }
        let raw =
            std::str::from_utf8(&pack.files["SKILL.md"]).map_err(|_| "Invalid staged SKILL.md")?;
        if refact_skills::pack_source::staged_requirements(raw)? != requirements
            || refact_skills::pack_source::staged_inline_hooks(raw)? != hooks
        {
            return Err("Parameters cannot change prerequisite or hook declarations".into());
        }
    }
    let prior = skill_review::read_baseline(&base, &pack.metadata.name).await?;
    match (replace, prior.is_some()) {
        (false, true) => return Err("destination already exists".into()),
        (true, false) => return Err("No installed skill at the selected scope to update".into()),
        _ => (),
    }
    let mut review = skill_review::describe(
        &pack,
        &format!("{} / {}", origin.review_origin, pack.metadata.path),
        prior.as_ref().map(|old| &old.tree),
        public_preview,
    )?;
    review.destination = Some(skill_review::ReviewDestination {
        scope: scope.to_owned(),
        path: base.join("skills").join(&pack.metadata.name),
    });
    let stage =
        skill_review::StagedInstall::new(pack, &review, base, prior, item_id, receipt_source)?;
    Ok((stage, review))
}

pub(super) fn skill_install_base(
    app: &AppState,
    project: &Path,
    scope: &str,
) -> Result<PathBuf, String> {
    let base = match scope {
        "global" => {
            dunce::canonicalize(&app.paths.config_dir).map_err(|_| "Invalid install scope")?
        }
        "local" if project.is_absolute() => dunce::canonicalize(project)
            .map_err(|_| "Invalid project root")?
            .join(".refact"),
        _ => return Err("Invalid scope or no project root".into()),
    };
    check_skill_base(&base, scope)?;
    Ok(base)
}

fn check_skill_base(base: &Path, scope: &str) -> Result<(), String> {
    if scope == "local" {
        let project = base.parent().ok_or("Invalid project scope")?;
        if dunce::canonicalize(project).ok().as_deref() != Some(project) {
            return Err("Project root no longer matches the staged scope".into());
        }
        match std::fs::symlink_metadata(base) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => (),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err("Invalid project skill scope".into()),
        }
    }
    Ok(())
}

// Replace placeholders once, with bounds before allocation. Values are never previews.
fn substitute_skill_params(text: &str, params: &HashMap<String, String>) -> Result<String, String> {
    let mut output = String::new();
    let mut rest = text;
    const LIMIT: usize = refact_skills::staged_review::MAX_SNAPSHOT_BYTES;
    while let Some((prefix, tail)) = rest.split_once("{{") {
        let Some((name, tail)) = tail.split_once("}}") else {
            break;
        };
        output.push_str(prefix);
        if let Some(value) = params.get(name) {
            if output.len() + value.len() > LIMIT {
                return Err("Personalized file exceeds staging limits".into());
            }
            output.push_str(value);
        } else {
            output.push_str("{{");
            output.push_str(name);
            output.push_str("}}");
        }
        rest = tail;
    }
    if output.len() + rest.len() > LIMIT {
        return Err("Personalized file exceeds staging limits".into());
    }
    output.push_str(rest);
    Ok(output)
}

pub async fn approve_skill(
    app: AppState,
    req: ApproveSkillRequest,
) -> Result<InstallMarketplaceItemResponse, String> {
    // Once publishing begins, a dropped HTTP connection must not cancel a rename/restore.
    tokio::spawn(commit_skill(app, req))
        .await
        .map_err(|_| "Skill commit did not complete")?
}

async fn commit_skill(
    app: AppState,
    req: ApproveSkillRequest,
) -> Result<InstallMarketplaceItemResponse, String> {
    let stage = app
        .integrations
        .skill_review_stages
        .take(req.stage_id, &req.digest, false)?;
    promote_skill(&app, stage).await
}

/// Manual clients approve this exact snapshot; Code Mode rechecks live policy before publication.
/// Dropping the request cannot cancel a publication in progress.
pub async fn promote_skill(
    app: &AppState,
    stage: super::skill_review::StagedInstall,
) -> Result<InstallMarketplaceItemResponse, String> {
    let app = app.clone();
    tokio::spawn(async move {
        let _boundary = if stage.upstream_update {
            Some(
                app.integrations
                    .skill_review_stages
                    .activation_boundary
                    .lock()
                    .await,
            )
        } else {
            None
        };
        let publish = app.integrations.skill_review_stages.publish.lock().await;
        check_skill_base(&stage.base, &stage.scope)?;
        let file_path = super::skill_review::publish_skill(&stage).await?;
        if stage.upstream_update {
            if let Some(root) = file_path.parent() {
                app.python_tool.skill_tool_grants.revoke_root(root);
            }
        }
        app.integrations
            .ext_cache_generation
            .fetch_add(1, Ordering::Release);
        drop(publish);
        if stage.upstream_update {
            if let Some(root) = file_path.parent() {
                super::skill_activation::retain_in_flight_for_update(&app, root).await;
            }
        }
        invalidate_slash_cache().await;
        Ok(InstallMarketplaceItemResponse {
            installed: true,
            scope: stage.scope,
            file_path: file_path.display().to_string(),
            item_id: stage.item_id,
            name: stage.pack.metadata.name,
        })
    })
    .await
    .map_err(|_| "Skill commit did not complete")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_install_rejects_direct_source_or_destination_arguments() {
        let id = uuid::Uuid::new_v4();
        let approved = serde_json::json!({"stage_id": id, "digest": "sha256:fixture"});
        assert!(serde_json::from_value::<ApproveSkillRequest>(approved.clone()).is_ok());
        for (key, value) in [
            ("source", "packs/notes"),
            ("scope", "global"),
            ("path", "other"),
        ] {
            let mut changed = approved.clone();
            changed[key] = serde_json::json!(value);
            assert!(serde_json::from_value::<ApproveSkillRequest>(changed).is_err());
        }
        assert!(serde_json::from_value::<ApproveSkillRequest>(
            serde_json::json!({"source": "packs/notes", "scope": "local"})
        )
        .is_err());
    }

    #[test]
    fn test_relative_path_is_safe() {
        assert!(relative_path_is_safe(Path::new("skills/foo")).is_ok());
        assert!(relative_path_is_safe(Path::new("../skills/foo")).is_err());
        assert!(relative_path_is_safe(Path::new("/etc/passwd")).is_err());
    }
}
