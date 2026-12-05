//! Shared source resolver for Code Mode and the marketplace. No subprocess,
//! checkout, credential helper, package hooks, installation or activation here.
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use refact_skills::{
    catalog::ResolutionCandidate,
    pack_source::{
        self as pack, PackSource, ResolvedPack, SourceError as E, SourceRequest, SourceTree,
        MAX_TREE_BYTES, MAX_TREE_ENTRIES,
    },
};
use serde::Serialize;
use url::Url;

use crate::app_state::AppState;
use super::{extensions_marketplace as market, skill_catalogs};

pub(crate) struct SourceContext<'a> {
    pub app: &'a AppState,
    pub project: &'a Path,
    /// Set only after a person explicitly approved this exact source operation.
    pub network: bool,
    /// Provider-destination audit for a model-visible workspace path.
    pub model: Option<&'a str>,
}

pub(crate) struct SourceInput {
    pub source: PackSource,
    pub catalog_id: Option<String>,
    pub version: Option<String>,
    pub provider: Option<refact_skills::catalog::CatalogProvider>,
    clawhub: Option<ClawHubVersion>,
}

struct ClawHubVersion {
    owner: String,
    slug: String,
    version: String,
}

pub(crate) async fn parse(app: &AppState, request: SourceRequest) -> Result<SourceInput, E> {
    if !request.source.starts_with("sk1_") {
        return Ok(SourceInput {
            source: request.parse()?,
            catalog_id: None,
            version: None,
            provider: None,
            clawhub: None,
        });
    }
    if request.git_ref.is_some() || request.path.is_some() || request.source.len() != 68 {
        return Err(E::InvalidSource);
    }
    let hit = skill_catalogs::exact_skill_catalog_candidate(&app.paths.config_dir, &request.source)
        .await
        .ok_or(E::NotCached)?;
    let locator = hit
        .item
        .resolution
        .as_ref()
        .ok_or(E::UnsupportedTransport)?;
    let mut clawhub = None;
    let source = match locator {
        ResolutionCandidate::ClawHubVersion {
            owner_handle,
            slug,
            version,
        } => {
            let mut url = Url::parse("https://clawhub.ai/api/v1/download").expect("fixed URL");
            url.query_pairs_mut()
                .append_pair("ownerHandle", owner_handle)
                .append_pair("slug", slug)
                .append_pair("version", version);
            clawhub = Some(ClawHubVersion {
                owner: owner_handle.clone(),
                slug: slug.clone(),
                version: version.clone(),
            });
            PackSource::Bundle {
                url,
                path: String::new(),
            }
        }
        _ => PackSource::from_locator(locator)?,
    };
    Ok(SourceInput {
        source,
        catalog_id: Some(request.source),
        version: hit.item.version,
        provider: Some(hit.item.provider_id),
        clawhub,
    })
}

pub(crate) async fn resolve_request(
    app: &AppState,
    project: &Path,
    source: String,
    git_ref: Option<String>,
    path: Option<String>,
    network: bool,
) -> Result<ResolvedSource, String> {
    let input = parse(
        app,
        SourceRequest {
            source,
            git_ref,
            path,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    SourceContext {
        app,
        project,
        network,
        model: None,
    }
    .resolve(input)
    .await
    .map_err(|e| e.to_string())
}

pub(crate) struct ResolvedSource {
    pub packs: Vec<ResolvedPack>,
    pub locator: PackSource,
    pub catalog_id: Option<String>,
    pub version: Option<String>,
    pub provider: Option<refact_skills::catalog::CatalogProvider>,
    pub review_origin: String,
    pub clawhub_identity: Option<(String, String, String)>,
    pub public_preview: bool,
}

impl SourceContext<'_> {
    pub async fn resolve(&self, input: SourceInput) -> Result<ResolvedSource, E> {
        let source = input.source;
        let mut identity = serde_json::to_string(&source).map_err(|_| E::InvalidSource)?;
        if let Some(id) = &input.catalog_id {
            identity.push_str(id);
        }
        let mut review_origin = match &source {
            PackSource::Local {
                path,
            } => format!("Workspace directory: {path}"),
            PackSource::Git {
                repository,
                path,
                ..
            } => format!("Git: {repository} (subdirectory: {path})"),
            PackSource::Bundle {
                url,
                path,
            } => {
                if let Some(v) = &input.clawhub {
                    format!("ClawHub: {}/{} (version {})", v.owner, v.slug, v.version)
                } else {
                    let mut url = url.clone();
                    url.set_query(None);
                    format!("ZIP: {url} (subdirectory: {path})")
                }
            }
            PackSource::Marketplace {
                id, ..
            } => format!("Configured marketplace: {id}"),
        };
        let mut public_preview = source.remote_url().is_some();
        let packs = match &source {
            PackSource::Local {
                path,
            } => {
                if !self.project.is_absolute() {
                    return Err(E::NotAllowed);
                }
                let canonical = dunce::canonicalize(self.project).map_err(|_| E::NotFound)?;
                identity.push_str(canonical.to_str().ok_or(E::UnsafePath)?);
                let tree = pack::directory_tree(&canonical, path).await?;
                self.audit(&canonical.join(path), &tree)?;
                pack::resolve_tree(tree, &identity, None)?
            }
            PackSource::Git {
                repository,
                git_ref,
                path,
            } => {
                if !self.network {
                    return Err(E::NotAllowed);
                }
                let repo = repository.clone();
                let addrs = public_addresses(&repo).await?;
                let proxy = GitTunnel::bind(&repo, addrs).await?;
                let proxy_address = proxy.url.clone();
                let git_ref = git_ref.clone();
                let path = path.clone();
                let (tree, commit) = tokio::time::timeout(
                    Duration::from_secs(15),
                    tokio::task::spawn_blocking(move || {
                        git_tree(repo, git_ref, &path, &proxy_address)
                    }),
                )
                .await
                .map_err(|_| E::Unavailable)?
                .map_err(|_| E::Unavailable)??;
                pack::resolve_tree(tree, &identity, Some(&commit))?
            }
            PackSource::Bundle {
                url,
                path,
            } => {
                if !self.network {
                    return Err(E::NotAllowed);
                }
                let inventory = if let Some(version) = &input.clawhub {
                    Some(clawhub_inventory(version).await?)
                } else {
                    None
                };
                let bytes = download(url, HTTP_LIMIT).await?;
                let path = path.clone();
                let tree = tokio::task::spawn_blocking(move || zip_tree(bytes, &path))
                    .await
                    .map_err(|_| E::Unavailable)??;
                if let Some(inventory) = inventory {
                    verify_clawhub_inventory(&tree, &inventory)?;
                }
                pack::resolve_tree(tree, &identity, input.version.as_deref())?
            }
            PackSource::Marketplace {
                id,
                item,
            } => {
                let (definition, root) = marketplace_root(self.app, id).await?;
                public_preview =
                    definition.source_kind == market::MarketplaceSourceKind::BuiltinEmbedded;
                // Use the existing manifest/scan adapter to preserve configured IDs.
                let entry = if let Some(item) = item {
                    let entries = market::load_items_for_source(
                        &root,
                        &definition,
                        market::MarketplaceKind::Skill,
                    )
                    .await
                    .map_err(|_| E::Unavailable)?;
                    let entry = entries
                        .into_iter()
                        .find(|entry| entry.id == *item)
                        .ok_or(E::NotFound)?;
                    Some(entry)
                } else {
                    None
                };
                let path = entry
                    .as_ref()
                    .map(|entry| entry.path.trim_start_matches("./"))
                    .unwrap_or_default();
                identity.push_str(
                    &serde_json::to_string(&(&definition.repo_url, path))
                        .map_err(|_| E::InvalidSource)?,
                );
                review_origin.push_str(&format!(" (subdirectory: {path})"));
                if let Some(url) = &definition
                    .repo_url
                    .as_deref()
                    .filter(|url| !market::is_local_source(url))
                    .and_then(|url| Url::parse(url).ok())
                {
                    if url.username().is_empty()
                        && url.password().is_none()
                        && url.query().is_none()
                        && url.fragment().is_none()
                    {
                        review_origin.push_str(&format!(" — {url}"));
                    }
                }
                let tree = pack::directory_tree(&root, path).await?;
                self.audit(&root.join(path), &tree)?;
                // Cached checkout contents may differ from HEAD; the exact tree digest is the revision.
                let mut packs = pack::resolve_tree(tree, &identity, None)?;
                if entry.is_some() {
                    packs.retain(|pack| pack.metadata.path.is_empty());
                    if packs.is_empty() {
                        return Err(E::NotFound);
                    }
                }
                packs
            }
        };
        Ok(ResolvedSource {
            packs,
            locator: source,
            catalog_id: input.catalog_id,
            version: input.version,
            provider: input.provider,
            review_origin,
            clawhub_identity: input.clawhub.map(|v| (v.owner, v.slug, v.version)),
            public_preview,
        })
    }

    fn audit(&self, root: &Path, tree: &SourceTree) -> Result<(), E> {
        let Some(model) = self.model else {
            return Ok(());
        };
        let filter =
            crate::privacy::filename_filter::committed(&self.app.gcx).map_err(|_| E::NotAllowed)?;
        let paths: Vec<_> = tree.paths().map(|p| root.join(p)).collect();
        filter
            .audit(
                &self.app.gcx,
                &crate::privacy::records::provider_destination(model),
                paths.iter().map(PathBuf::as_path),
            )
            .map_err(|_| E::NotAllowed)
    }
}

pub(super) async fn marketplace_root(
    app: &AppState,
    id: &str,
) -> Result<(market::ExtensionsMarketplaceSource, PathBuf), E> {
    let sources = market::load_all_sources(&app.paths.config_dir)
        .await
        .map_err(|_| E::Unavailable)?;
    let definition = sources
        .into_iter()
        .find(|s| s.id == id && s.supported_kinds.contains(&market::MarketplaceKind::Skill))
        .ok_or(E::NotFound)?;
    let root = configured_marketplace_root(app, &definition)?;
    Ok((definition, root))
}

fn configured_marketplace_root(
    app: &AppState,
    definition: &market::ExtensionsMarketplaceSource,
) -> Result<PathBuf, E> {
    if !definition.enabled {
        return Err(E::Disabled);
    }
    let id = &definition.id;
    if (SourceRequest {
        source: format!("marketplace:{id}"),
        git_ref: None,
        path: None,
    })
    .parse()
    .is_err()
    {
        return Err(E::InvalidSource);
    }
    let root = match definition.source_kind {
        market::MarketplaceSourceKind::BuiltinEmbedded => {
            market::embedded_source_dir(id).map_err(|_| E::Unavailable)?
        }
        _ => {
            let url = definition.repo_url.as_deref().ok_or(E::InvalidSource)?;
            if market::is_local_source(url) {
                PathBuf::from(url)
            } else {
                market::source_cache_dir(&app.paths.cache_dir, id)
            }
        }
    };
    if !root.is_dir() {
        return Err(E::NotCached);
    }
    Ok(root)
}

/// Emit query/configured source identifiers but never body, params or previews.
#[derive(Serialize)]
pub(crate) struct MarketplaceLead {
    pub catalog_id: String,
    pub source_id: String,
    pub name: String,
    pub description: String,
    pub source_url: Option<Url>,
    pub verification: &'static str,
}

pub(crate) async fn cached_marketplace_leads(
    app: &AppState,
    query: &str,
) -> (Vec<MarketplaceLead>, BTreeMap<String, E>) {
    let Ok(sources) = market::load_all_sources(&app.paths.config_dir).await else {
        return (
            Vec::new(),
            BTreeMap::from([("configuration".into(), E::Unavailable)]),
        );
    };
    let words: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut results = Vec::new();
    let mut states = BTreeMap::new();
    for source in sources
        .into_iter()
        .filter(|s| s.supported_kinds.contains(&market::MarketplaceKind::Skill))
        .take(32)
    {
        let items = async {
            let root = configured_marketplace_root(app, &source)?;
            market::load_items_for_source(&root, &source, market::MarketplaceKind::Skill)
                .await
                .map_err(|_| E::Unavailable)
        }
        .await;
        let items = match items {
            Ok(items) => items,
            Err(e) => {
                states.insert(bounded(&source.id), e);
                continue;
            }
        };
        let source_url = source
            .repo_url
            .as_ref()
            .and_then(|url| {
                SourceRequest {
                    source: url.clone(),
                    path: None,
                    git_ref: None,
                }
                .parse()
                .ok()
            })
            .and_then(|p| p.remote_url().cloned());
        for item in items.into_iter().take(512) {
            let name = bounded(&item.name);
            let description = bounded(&item.description);
            if words.is_empty()
                || !words.iter().any(|w| {
                    name.to_lowercase().contains(w) || description.to_lowercase().contains(w)
                })
            {
                continue;
            }
            let catalog_id = pack::marketplace_id(&source.id, &item.id);
            if (SourceRequest {
                source: catalog_id.clone(),
                git_ref: None,
                path: None,
            })
            .parse()
            .is_err()
            {
                continue;
            }
            results.push(MarketplaceLead {
                catalog_id,
                source_id: source.id.clone(),
                name,
                description,
                source_url: source_url.clone(),
                verification: "unverified",
            });
            if results.len() >= 128 {
                break;
            }
        }
        if results.len() >= 128 {
            break;
        }
    }
    results.sort_by(|a, b| (&a.name, &a.catalog_id).cmp(&(&b.name, &b.catalog_id)));
    (results, states)
}

fn bounded(text: &str) -> String {
    text[..text.floor_char_boundary(300)]
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

const HTTP_LIMIT: usize = 16 * 1024 * 1024;
const GIT_LIMIT: usize = 32 * 1024 * 1024;
static GIT_LANES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

async fn public_addresses(url: &Url) -> Result<Vec<SocketAddr>, E> {
    let host = url.host_str().ok_or(E::NotAllowed)?;
    let port = url.port_or_known_default().ok_or(E::NotAllowed)?;
    if !host.contains('.') || host.ends_with('.') {
        return Err(E::NotAllowed);
    }
    let addrs: Vec<_> = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| E::Unavailable)?
    .map_err(|_| E::Unavailable)?
    .take(17)
    .collect();
    if addrs.is_empty() || addrs.len() > 16 || addrs.iter().any(|a| !public_ip(a.ip())) {
        return Err(E::NotAllowed);
    }
    Ok(addrs)
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !matches!(a, 0 | 10 | 127 | 224..=255)
                && !ip.is_link_local()
                && !ip.is_private()
                && !ip.is_documentation()
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (18..=19).contains(&b))
                && !(a == 192 && b == 0 && matches!(c, 0 | 2))
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            // Global unicast only; avoid transition and special-use prefixes.
            (s[0] & 0xe000) == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && (s[1] <= 0x01ff || s[1] == 0x0db8))
                && (s[0] & 0xfff0) != 0x3ff0
        }
    }
}

async fn download(url: &Url, max_bytes: usize) -> Result<Vec<u8>, E> {
    let addrs = public_addresses(url).await?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .referer(false)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(12))
        .resolve_to_addrs(url.host_str().ok_or(E::NotAllowed)?, &addrs)
        .build()
        .map_err(|_| E::Unavailable)?;
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|_| E::Unavailable)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(E::NotFound);
    }
    if response.status() != reqwest::StatusCode::OK {
        return Err(E::Unavailable);
    }
    if response
        .content_length()
        .is_some_and(|n| n > max_bytes as u64)
    {
        return Err(E::LimitExceeded);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| E::Unavailable)? {
        if chunk.len() > max_bytes - bytes.len() {
            return Err(E::LimitExceeded);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(serde::Deserialize)]
struct VersionResponse {
    skill: VersionSkill,
    version: VersionMetadata,
}
#[derive(serde::Deserialize)]
struct VersionSkill {
    slug: String,
}
#[derive(serde::Deserialize)]
struct VersionMetadata {
    version: String,
    files: Vec<VersionFile>,
}
#[derive(serde::Deserialize)]
struct VersionFile {
    path: String,
    size: usize,
    sha256: String,
}

async fn clawhub_inventory(request: &ClawHubVersion) -> Result<Vec<VersionFile>, E> {
    let mut url = Url::parse("https://clawhub.ai/api/v1/skills/").expect("fixed URL");
    url.path_segments_mut()
        .expect("hierarchical URL")
        .pop_if_empty()
        .push(&request.slug)
        .push("versions")
        .push(&request.version);
    url.query_pairs_mut()
        .append_pair("ownerHandle", &request.owner);
    let response: VersionResponse =
        serde_json::from_slice(&download(&url, 512 * 1024).await?).map_err(|_| E::InvalidPack)?;
    if response.skill.slug != request.slug || response.version.version != request.version {
        return Err(E::StaleCandidate);
    }
    Ok(response.version.files)
}

fn verify_clawhub_inventory(tree: &SourceTree, expected: &[VersionFile]) -> Result<(), E> {
    use sha2::{Digest, Sha256};
    if expected.is_empty() || expected.len() > MAX_TREE_ENTRIES {
        return Err(E::InvalidPack);
    }
    let mut seen = std::collections::HashSet::new();
    for entry in expected {
        pack::check_path(&entry.path, false)?;
        if entry.path == "_meta.json" || !seen.insert(entry.path.as_str()) {
            return Err(E::InvalidPack);
        }
        let file = tree.file(&entry.path).ok_or(E::InvalidPack)?;
        if file.len() != entry.size
            || !format!("{:x}", Sha256::digest(file)).eq_ignore_ascii_case(&entry.sha256)
        {
            return Err(E::InvalidPack);
        }
    }
    if tree
        .paths()
        .any(|path| path != "_meta.json" && !seen.contains(path))
    {
        return Err(E::InvalidPack);
    }
    Ok(())
}

fn zip_tree(bytes: Vec<u8>, subdir: &str) -> Result<SourceTree, E> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| E::UnsupportedTransport)?;
    if zip.len() > MAX_TREE_ENTRIES {
        return Err(E::LimitExceeded);
    }
    let mut tree = SourceTree::default();
    let mut remaining = MAX_TREE_BYTES;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|_| E::InvalidPack)?;
        let name = std::str::from_utf8(entry.name_raw())
            .map_err(|_| E::UnsafePath)?
            .trim_end_matches('/')
            .to_owned();
        pack::check_path(&name, false)?;
        if entry.is_symlink() {
            return Err(E::UnsafePath);
        }
        if entry.is_dir() {
            continue;
        }
        if entry
            .unix_mode()
            .is_some_and(|mode| !matches!(mode & 0o170000, 0 | 0o100000))
        {
            return Err(E::UnsafePath);
        }
        let path = if subdir.is_empty() {
            name.as_str()
        } else if let Some(path) = name.strip_prefix(subdir).and_then(|r| r.strip_prefix('/')) {
            path
        } else {
            continue;
        };
        if entry.size() > remaining as u64 {
            return Err(E::LimitExceeded);
        }
        let mut bytes = Vec::new();
        (&mut entry)
            .take(remaining as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| E::InvalidPack)?;
        remaining = remaining.checked_sub(bytes.len()).ok_or(E::LimitExceeded)?;
        tree.insert_regular(
            path.into(),
            bytes,
            entry.unix_mode().is_some_and(|m| m & 0o111 != 0),
        )?;
    }
    Ok(tree)
}

/// libgit2 has no per-request DNS resolver. Force its HTTPS traffic through
/// a short-lived CONNECT tunnel whose only destination is the IPs we checked.
/// libgit2 still authenticates the original name in TLS through this tunnel.
struct GitTunnel {
    url: String,
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for GitTunnel {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl GitTunnel {
    async fn bind(url: &Url, addresses: Vec<SocketAddr>) -> Result<Self, E> {
        let authority = format!("{}:443", url.host_str().ok_or(E::NotAllowed)?);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| E::Unavailable)?;
        let address = listener.local_addr().map_err(|_| E::Unavailable)?;
        let worker = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            for _ in 0..8 {
                let Ok((client, _)) = listener.accept().await else {
                    break;
                };
                connections.spawn(tunnel_one(client, authority.clone(), addresses.clone()));
                while connections.try_join_next().is_some() {}
            }
            while connections.join_next().await.is_some() {}
        });
        Ok(Self {
            url: format!("http://{address}"),
            worker,
        })
    }
}

async fn tunnel_one(
    mut client: tokio::net::TcpStream,
    authority: String,
    addresses: Vec<SocketAddr>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let connect = async {
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            if header.len() == 8192 {
                return Err(E::LimitExceeded);
            }
            header.push(client.read_u8().await.map_err(|_| E::Unavailable)?);
        }
        let request = std::str::from_utf8(&header).map_err(|_| E::NotAllowed)?;
        let first = request.lines().next().ok_or(E::NotAllowed)?;
        if first != format!("CONNECT {authority} HTTP/1.1")
            && first != format!("CONNECT {authority} HTTP/1.0")
        {
            return Err(E::NotAllowed);
        }
        let mut upstream = tokio::net::TcpStream::connect(addresses.as_slice())
            .await
            .map_err(|_| E::Unavailable)?;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .map_err(|_| E::Unavailable)?;
        tokio::io::copy_bidirectional(&mut client, &mut upstream)
            .await
            .map_err(|_| E::Unavailable)?;
        Ok(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(14), connect).await;
}

fn git_tree(
    url: Url,
    git_ref: Option<String>,
    subdir: &str,
    proxy: &str,
) -> Result<(SourceTree, String), E> {
    let _slot = GIT_LANES.try_acquire().map_err(|_| E::Unavailable)?;
    let start = std::time::Instant::now();
    let temporary = tempfile::tempdir().map_err(|_| E::Unavailable)?;
    let mut init = git2::RepositoryInitOptions::new();
    init.bare(true).external_template(false);
    let repo = git2::Repository::init_opts(temporary.path(), &init).map_err(|_| E::Unavailable)?;
    repo.config()
        .and_then(|mut config| config.set_bool("http.sslVerify", true))
        .map_err(|_| E::Unavailable)?;
    let mut remote = repo
        .remote_anonymous(url.as_str())
        .map_err(|_| E::Unavailable)?;
    if remote.url() != Some(url.as_str()) {
        return Err(E::NotAllowed);
    }
    let mut callbacks = git2::RemoteCallbacks::new();
    let host = url.host_str().ok_or(E::NotAllowed)?.to_owned();
    callbacks.certificate_check(move |_, valid_host| {
        // Passthrough retains libgit2's certificate failure instead of overriding it.
        if valid_host == host {
            Ok(git2::CertificateCheckStatus::CertificatePassthrough)
        } else {
            Err(git2::Error::from_str("unexpected skill source TLS host"))
        }
    });
    callbacks.credentials(|_, _, _| Err(git2::Error::from_str("no credentials for skill sources")));
    let mut exceeded = false;
    callbacks.transfer_progress(|stats| {
        exceeded = stats.received_bytes() > GIT_LIMIT;
        !exceeded && start.elapsed() < Duration::from_secs(14)
    });
    let mut proxy_options = git2::ProxyOptions::new();
    proxy_options.url(proxy);
    let mut options = git2::FetchOptions::new();
    options
        .depth(1)
        .download_tags(git2::AutotagOption::None)
        .follow_redirects(git2::RemoteRedirect::None)
        .proxy_options(proxy_options)
        .remote_callbacks(callbacks);
    let requested = git_ref.as_deref().unwrap_or("HEAD");
    let refs = if requested == "HEAD"
        || requested.starts_with("refs/")
        || (requested.len() == 40 && requested.bytes().all(|x| x.is_ascii_hexdigit()))
    {
        vec![requested.to_owned()]
    } else {
        vec![
            format!("refs/heads/{requested}"),
            format!("refs/tags/{requested}"),
        ]
    };
    let fetched = refs.iter().any(|r| {
        remote
            .fetch(
                &[format!("+{r}:refs/refact/pack")],
                Some(&mut options),
                None,
            )
            .is_ok()
    });
    drop(options);
    if !fetched {
        return Err(if exceeded {
            E::LimitExceeded
        } else {
            E::Unavailable
        });
    }
    let commit = repo
        .find_reference("refs/refact/pack")
        .and_then(|r| r.peel_to_commit())
        .map_err(|_| E::Unavailable)?;
    if requested.len() == 40
        && requested.bytes().all(|x| x.is_ascii_hexdigit())
        && !commit.id().to_string().eq_ignore_ascii_case(requested)
    {
        return Err(E::StaleCandidate);
    }
    let mut git_tree = commit.tree().map_err(|_| E::Unavailable)?;
    if !subdir.is_empty() {
        git_tree = git_tree
            .get_path(Path::new(subdir))
            .and_then(|e| repo.find_tree(e.id()))
            .map_err(|_| E::NotFound)?;
    }
    let mut tree = SourceTree::default();
    let mut count = 0;
    let mut remaining = MAX_TREE_BYTES;
    fn walk(
        repo: &git2::Repository,
        git: &git2::Tree<'_>,
        prefix: &str,
        out: &mut SourceTree,
        count: &mut usize,
        remaining: &mut usize,
    ) -> Result<(), E> {
        for entry in git {
            *count += 1;
            if *count > MAX_TREE_ENTRIES {
                return Err(E::LimitExceeded);
            }
            let name = entry.name().ok_or(E::UnsafePath)?;
            let path = format!("{prefix}{name}");
            pack::check_path(&path, false)?;
            match entry.filemode() {
                0o040000 => walk(
                    repo,
                    &repo.find_tree(entry.id()).map_err(|_| E::InvalidPack)?,
                    &format!("{path}/"),
                    out,
                    count,
                    remaining,
                )?,
                0o100644 | 0o100755 => {
                    let blob = repo.find_blob(entry.id()).map_err(|_| E::InvalidPack)?;
                    *remaining = remaining.checked_sub(blob.size()).ok_or(E::LimitExceeded)?;
                    out.insert_regular(
                        path,
                        blob.content().to_vec(),
                        entry.filemode() == 0o100755,
                    )?;
                }
                _ => return Err(E::UnsafePath),
            }
        }
        Ok(())
    }
    walk(&repo, &git_tree, "", &mut tree, &mut count, &mut remaining)?;
    Ok((tree, commit.id().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_bytes(path: &str, body: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(body).unwrap();
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn isolated_zip_and_clawhub_inventory() {
        use sha2::{Digest, Sha256};
        let content = b"---\nname: notes\ndescription: Format meeting notes\n---\nHidden body";
        let tree = zip_tree(zip_bytes("skills/notes/SKILL.md", content), "skills/notes").unwrap();
        let mut inventory = vec![VersionFile {
            path: "SKILL.md".into(),
            size: content.len(),
            sha256: format!("{:x}", Sha256::digest(content)),
        }];
        assert!(verify_clawhub_inventory(&tree, &inventory).is_ok());
        inventory[0].size -= 1;
        assert_eq!(
            verify_clawhub_inventory(&tree, &inventory),
            Err(E::InvalidPack)
        );
        assert!(matches!(
            zip_tree(zip_bytes("../SKILL.md", content), ""),
            Err(E::UnsafePath)
        ));
        let packs = pack::resolve_tree(tree, "zip-fixture", Some("1.2.3")).unwrap();
        assert_eq!(packs[0].metadata.revision, "1.2.3");
        assert!(!serde_json::to_string(&packs[0].metadata)
            .unwrap()
            .contains("Hidden body"));
    }

    #[test]
    fn refuses_private_and_special_dns_destinations() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "169.254.169.254",
            "100.64.0.1",
            "198.18.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(public_ip("1.1.1.1".parse().unwrap()));
    }
}
