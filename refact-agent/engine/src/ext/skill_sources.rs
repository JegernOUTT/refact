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
    provenance::{GitHubRequest, PackageRequest, RequestedSelector, ResolvedRevision},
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
            let selected = ClawHubVersion {
                owner: owner_handle.clone(),
                slug: slug.clone(),
                version: version.clone(),
            };
            let url = clawhub_download_url(&selected);
            clawhub = Some(selected);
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
    pub public_preview: bool,
    pub install_origin: InstallOrigin,
}

/// Transport-resolved, engine-owned inputs to durable provenance; no credentials.
#[derive(Clone)]
pub(crate) struct InstallOrigin {
    locator: PackSource,
    catalog_id: Option<String>,
    clawhub: Option<(String, String, String)>,
    workspace: Option<PathBuf>,
    marketplace: Option<(market::ExtensionsMarketplaceSource, String, PathBuf)>,
    pub marketplace_item: Option<market::MarketplaceItem>,
    pub review_origin: String,
    pub public_preview: bool,
}

impl InstallOrigin {
    pub fn provenance(
        &self,
        candidate: &ResolvedPack,
    ) -> Result<
        (
            refact_skills::provenance::RequestedSelector,
            refact_skills::provenance::ResolvedRevision,
        ),
        String,
    > {
        use refact_skills::provenance::{
            PackageRequest, RequestedSelector as Selector, ResolvedRevision as Exact, Sha256Digest,
        };
        let digest = || {
            Sha256Digest::try_from(candidate.metadata.revision.clone()).map_err(|e| e.to_string())
        };
        let join = |prefix: &str| {
            [prefix, &candidate.metadata.path]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("/")
        };
        if let Some((owner, slug, version)) = &self.clawhub {
            return Ok((
                Selector::ClawHub {
                    owner: owner.clone(),
                    slug: slug.clone(),
                    version: PackageRequest::Exact {
                        version: version.clone(),
                    },
                },
                Exact::ClawHub {
                    version: version.clone(),
                },
            ));
        }
        Ok(match &self.locator {
            PackSource::Local {
                path,
            } => (
                Selector::Workspace {
                    root: self
                        .workspace
                        .as_deref()
                        .and_then(Path::to_str)
                        .ok_or("Invalid source workspace")?
                        .into(),
                    path: join(path),
                },
                Exact::Snapshot {
                    source_digest: digest()?,
                },
            ),
            PackSource::Git {
                repository,
                git_ref,
                path,
            } => (
                Selector::Git {
                    repository: repository.to_string(),
                    reference: git_ref.clone(),
                    path: join(path),
                    catalog_id: self.catalog_id.clone(),
                },
                Exact::Git {
                    commit: candidate.metadata.revision.clone(),
                },
            ),
            PackSource::Bundle {
                url,
                path,
            } => (
                Selector::Web {
                    url: url.to_string(),
                    path: join(path),
                    catalog_id: self.catalog_id.clone(),
                },
                Exact::Snapshot {
                    source_digest: digest()?,
                },
            ),
            PackSource::Marketplace {
                id,
                item,
            } => {
                let (definition, path, root) = self
                    .marketplace
                    .as_ref()
                    .ok_or("Missing marketplace source identity")?;
                if definition.source_kind == market::MarketplaceSourceKind::BuiltinEmbedded
                    && item.is_some()
                {
                    (
                        Selector::Embedded {
                            source_id: id.clone(),
                            item_id: item.clone().unwrap(),
                        },
                        Exact::Embedded {
                            bundle_digest: digest()?,
                        },
                    )
                } else {
                    let (canonical_reference, local_root) =
                        marketplace_identity(definition, root).map_err(|e| e.to_string())?;
                    (
                        Selector::Marketplace {
                            source_id: id.clone(),
                            item_id: item.clone(),
                            path: join(path),
                            canonical_reference,
                            local_root,
                        },
                        Exact::Snapshot {
                            source_digest: digest()?,
                        },
                    )
                }
            }
        })
    }
}

impl SourceContext<'_> {
    pub async fn resolve(&self, input: SourceInput) -> Result<ResolvedSource, E> {
        let source = input.source;
        let mut resolved_locator = source.clone();
        let mut workspace = None;
        let mut marketplace = None;
        let mut marketplace_item = None;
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
                    format!("HTTPS: {url} (subdirectory: {path})")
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
                workspace = Some(canonical.clone());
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
                let auth = configured_auth(self.app, repository).await?;
                public_preview = auth.is_none();
                let (tree, commit, selected_ref) =
                    fetch_git(repository.clone(), git_ref.clone(), path.clone(), auth).await?;
                resolved_locator = PackSource::Git {
                    repository: repository.clone(),
                    git_ref: git_ref.as_ref().map(|_| selected_ref),
                    path: path.clone(),
                };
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
                let auth = if inventory.is_none() {
                    configured_auth(self.app, url).await?
                } else {
                    None
                };
                public_preview &= auth.is_none();
                let download = download_with_auth(url, HTTP_LIMIT, auth.as_ref()).await;
                let subdirectory = path.clone();
                if let Some(inventory) = inventory {
                    let tree = tokio::task::spawn_blocking({
                        let bytes = download?;
                        move || zip_tree(bytes, &subdirectory)
                    })
                    .await
                    .map_err(|_| E::Unavailable)??;
                    verify_clawhub_inventory(&tree, &inventory)?;
                    pack::resolve_tree(tree, &identity, input.version.as_deref())?
                } else {
                    let sniffed = match download {
                        Ok(bytes) => {
                            tokio::task::spawn_blocking(move || direct_tree(bytes, &subdirectory))
                                .await
                                .map_err(|_| E::Unavailable)?
                        }
                        Err(E::NotFound) => Err(E::DirectPackRequired),
                        Err(error) => return Err(error),
                    };
                    match sniffed {
                        Ok(tree) => pack::resolve_tree(tree, &identity, None)?,
                        Err(E::DirectPackRequired) if is_smart_git(url, auth.as_ref()).await? => {
                            let (tree, commit, _) =
                                fetch_git(url.clone(), None, path.clone(), auth).await?;
                            resolved_locator = PackSource::Git {
                                repository: url.clone(),
                                git_ref: None,
                                path: path.clone(),
                            };
                            pack::resolve_tree(tree, &identity, Some(&commit))?
                        }
                        Err(error) => return Err(error),
                    }
                }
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
                marketplace = Some((definition.clone(), path.to_owned(), root.clone()));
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
                marketplace_item = entry;
                packs
            }
        };
        Ok(ResolvedSource {
            packs,
            install_origin: InstallOrigin {
                locator: resolved_locator.clone(),
                catalog_id: input.catalog_id.clone(),
                clawhub: input.clawhub.map(|v| (v.owner, v.slug, v.version)),
                workspace,
                marketplace,
                marketplace_item,
                review_origin: review_origin.clone(),
                public_preview,
            },
            locator: resolved_locator,
            catalog_id: input.catalog_id,
            version: input.version,
            provider: input.provider,
            review_origin,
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

/// A configured ID alone is not authority to follow a repointed source.
fn marketplace_identity(
    definition: &market::ExtensionsMarketplaceSource,
    root: &Path,
) -> Result<(Option<String>, Option<String>), E> {
    let Some(url) = definition.repo_url.as_deref() else {
        return if definition.source_kind == market::MarketplaceSourceKind::BuiltinEmbedded {
            Ok((None, None))
        } else {
            Err(E::InvalidSource)
        };
    };
    if market::is_local_source(url) {
        let root = dunce::canonicalize(root).map_err(|_| E::NotFound)?;
        return Ok((None, Some(root.to_str().ok_or(E::UnsafePath)?.into())));
    }
    let canonical = pack::https_url(url)?;
    Ok((Some(canonical.to_string()), None))
}

async fn marketplace_definition(
    app: &AppState,
    id: &str,
) -> Result<market::ExtensionsMarketplaceSource, E> {
    let definition = market::load_all_sources(&app.paths.config_dir)
        .await
        .map_err(|_| E::Unavailable)?
        .into_iter()
        .find(|s| s.id == id && s.supported_kinds.contains(&market::MarketplaceKind::Skill))
        .ok_or(E::NotFound)?;
    if !definition.enabled {
        return Err(E::Disabled);
    }
    Ok(definition)
}

/// Used for a distinct source-read approval. No transport or credentials are consulted here.
pub(super) fn tracked_network_source(selector: &RequestedSelector) -> Option<&str> {
    match selector {
        RequestedSelector::Git {
            repository, ..
        } => Some(repository),
        RequestedSelector::Web {
            url, ..
        } => Some(url),
        RequestedSelector::GitHub {
            ..
        } => Some("https://github.com"),
        RequestedSelector::ClawHub {
            ..
        } => Some("https://clawhub.ai"),
        RequestedSelector::Marketplace {
            canonical_reference,
            ..
        } => canonical_reference.as_deref(),
        _ => None,
    }
}

pub(super) struct TrackedPack {
    pub pack: ResolvedPack,
    pub revision: ResolvedRevision,
    pub origin: String,
    pub public_preview: bool,
}

impl SourceContext<'_> {
    /// Resolve only the installed locator's exact pack directory; never pick a different
    /// directory, transport, or source from the response.
    pub(super) async fn resolve_tracked(
        &self,
        selector: &RequestedSelector,
    ) -> Result<TrackedPack, E> {
        use RequestedSelector as S;
        use ResolvedRevision as R;
        selector.validate().map_err(|_| E::InvalidSource)?;
        if tracked_network_source(selector).is_some() && !self.network {
            return Err(E::NotAllowed);
        }
        let mut marketplace_commit = None;
        let (tree, exact, origin, public_preview) = match selector {
            S::Workspace {
                root,
                path,
            } => {
                let root = Path::new(root);
                if !self.project.is_absolute()
                    || dunce::canonicalize(self.project).ok().as_deref() != Some(root)
                {
                    return Err(E::NotAllowed);
                }
                let tree = pack::directory_tree(root, path).await?;
                self.audit(&root.join(path), &tree)?;
                (
                    tree,
                    None,
                    format!("Workspace: {}", root.join(path).display()),
                    false,
                )
            }
            S::Git {
                repository,
                reference,
                path,
                ..
            } => {
                let url = pack::https_url(repository)?;
                let auth = configured_auth(self.app, &url).await?;
                let public = auth.is_none();
                let (tree, commit, _) =
                    fetch_git(url, reference.clone(), path.clone(), auth).await?;
                (
                    tree,
                    Some(R::Git {
                        commit,
                    }),
                    format!("Git: {repository} / {path}"),
                    public,
                )
            }
            S::GitHub {
                owner,
                repo,
                revision,
                path,
            } => {
                let url = pack::https_url(&format!("https://github.com/{owner}/{repo}.git"))?;
                let reference = match revision {
                    GitHubRequest::DefaultBranch {} => None,
                    GitHubRequest::Branch {
                        name,
                    } => Some(format!("refs/heads/{name}")),
                    GitHubRequest::Tag {
                        name,
                    } => Some(format!("refs/tags/{name}")),
                    GitHubRequest::Commit {
                        oid,
                    } => Some(oid.clone()),
                };
                let auth = configured_auth(self.app, &url).await?;
                let public = auth.is_none();
                let origin = format!("GitHub: {url} / {path}");
                let (tree, commit, _) = fetch_git(url, reference, path.clone(), auth).await?;
                (
                    tree,
                    Some(R::GitHub {
                        commit,
                    }),
                    origin,
                    public,
                )
            }
            S::Web {
                url,
                path,
                ..
            } => {
                let canonical = pack::https_url(url)?;
                let auth = configured_auth(self.app, &canonical).await?;
                let bytes = download_with_auth(&canonical, HTTP_LIMIT, auth.as_ref()).await?;
                let dir = path.clone();
                let tree = tokio::task::spawn_blocking(move || direct_tree(bytes, &dir))
                    .await
                    .map_err(|_| E::Unavailable)??;
                (
                    tree,
                    None,
                    format!("HTTPS: {canonical} / {path}"),
                    auth.is_none(),
                )
            }
            S::ClawHub {
                owner,
                slug,
                version,
            } => {
                let version = match version {
                    PackageRequest::Exact {
                        version,
                    } => version.clone(),
                    PackageRequest::Latest {} => clawhub_latest(owner, slug).await?,
                };
                let requested = ClawHubVersion {
                    owner: owner.clone(),
                    slug: slug.clone(),
                    version: version.clone(),
                };
                let inventory = clawhub_inventory(&requested).await?;
                let bytes = download(&clawhub_download_url(&requested), HTTP_LIMIT).await?;
                let tree = tokio::task::spawn_blocking(move || zip_tree(bytes, ""))
                    .await
                    .map_err(|_| E::Unavailable)??;
                verify_clawhub_inventory(&tree, &inventory)?;
                (
                    tree,
                    Some(R::ClawHub {
                        version,
                    }),
                    format!("ClawHub: {owner}/{slug}"),
                    true,
                )
            }
            S::Embedded {
                source_id,
                item_id,
            } => {
                let (definition, root) = marketplace_root(self.app, source_id).await?;
                if definition.source_kind != market::MarketplaceSourceKind::BuiltinEmbedded {
                    return Err(E::NotAllowed);
                }
                let path = tracked_item_path(&definition, &root, item_id).await?;
                let tree = pack::directory_tree(&root, &path).await?;
                (
                    tree,
                    None,
                    format!("Bundled marketplace: {source_id}/{item_id}"),
                    true,
                )
            }
            S::Marketplace {
                source_id,
                item_id,
                path,
                canonical_reference,
                local_root,
            } => {
                let definition = marketplace_definition(self.app, source_id).await?;
                if definition.source_kind == market::MarketplaceSourceKind::BuiltinEmbedded {
                    if canonical_reference.is_some() || local_root.is_some() || item_id.is_some() {
                        return Err(E::NotAllowed);
                    }
                    let root = configured_marketplace_root(self.app, &definition)?;
                    let tree = pack::directory_tree(&root, path).await?;
                    (
                        tree,
                        None,
                        format!("Bundled marketplace: {source_id} / {path}"),
                        true,
                    )
                } else if let Some(reference) = canonical_reference {
                    let (canonical, _) = marketplace_identity(&definition, Path::new(""))?;
                    if canonical.as_ref() != Some(reference) {
                        return Err(E::NotAllowed);
                    }
                    let (repo, _) =
                        market::normalize_github_source(reference).map_err(|_| E::InvalidSource)?;
                    let url = pack::https_url(&format!("https://github.com/{repo}.git"))?;
                    let auth = configured_auth(self.app, &url).await?;
                    let (tree, commit, _) = fetch_git(
                        url,
                        None,
                        if item_id.is_some() {
                            String::new()
                        } else {
                            path.clone()
                        },
                        auth,
                    )
                    .await?;
                    marketplace_commit = Some(commit);
                    // Resolve the item in the fetched revision, not a previously cached checkout.
                    let tree = if let Some(item) = item_id {
                        let temp = materialize_marketplace_index(&tree).await?;
                        if tracked_item_path(&definition, temp.path(), item).await? != *path {
                            return Err(E::StaleCandidate);
                        }
                        tree.scoped(path)?
                    } else {
                        tree
                    };
                    (
                        tree,
                        None,
                        format!("Marketplace: {source_id} — {reference} / {path}"),
                        false,
                    )
                } else {
                    let root = configured_marketplace_root(self.app, &definition)?;
                    let (_, canonical) = marketplace_identity(&definition, &root)?;
                    let canonical = canonical
                        .filter(|canonical| Some(canonical) == local_root.as_ref())
                        .ok_or(E::NotAllowed)?;
                    let root = Path::new(&canonical);
                    if let Some(item) = item_id {
                        if tracked_item_path(&definition, root, item).await? != *path {
                            return Err(E::StaleCandidate);
                        }
                    }
                    let tree = pack::directory_tree(root, path).await?;
                    self.audit(&root.join(path), &tree)?;
                    (
                        tree,
                        None,
                        format!("Marketplace: {source_id} / {path}"),
                        false,
                    )
                }
            }
        };
        let revision_label = match &exact {
            Some(
                R::Git {
                    commit,
                }
                | R::GitHub {
                    commit,
                },
            ) => Some(commit.as_str()),
            Some(R::ClawHub {
                version,
            }) => Some(version.as_str()),
            _ => None,
        };
        let identity = serde_json::to_string(selector).map_err(|_| E::InvalidSource)?;
        let mut pack = pack::resolve_tree(tree, &identity, revision_label)?
            .into_iter()
            .find(|p| p.metadata.path.is_empty())
            .ok_or(E::InvalidPack)?;
        let revision = match exact {
            Some(revision) => revision,
            None => {
                let digest = pack
                    .metadata
                    .revision
                    .clone()
                    .try_into()
                    .map_err(|_| E::InvalidPack)?;
                if let Some(commit) = marketplace_commit {
                    pack.metadata.revision = commit.clone();
                    R::MarketplaceGit {
                        commit,
                        source_digest: digest,
                    }
                } else if matches!(selector, S::Embedded { .. }) {
                    R::Embedded {
                        bundle_digest: digest,
                    }
                } else {
                    R::Snapshot {
                        source_digest: digest,
                    }
                }
            }
        };
        Ok(TrackedPack {
            pack,
            revision,
            origin,
            public_preview,
        })
    }
}

async fn tracked_item_path(
    definition: &market::ExtensionsMarketplaceSource,
    root: &Path,
    id: &str,
) -> Result<String, E> {
    let items = market::load_items_for_source(root, definition, market::MarketplaceKind::Skill)
        .await
        .map_err(|_| E::Unavailable)?;
    let mut matches = items.into_iter().filter(|item| item.id == id);
    let item = matches.next().ok_or(E::NotFound)?;
    if matches.next().is_some() {
        return Err(E::Ambiguous);
    }
    let path = item.path.trim_start_matches("./");
    pack::check_path(path, true)?;
    Ok(path.into())
}

/// The existing marketplace parser reads directories. Materialize only its input
/// metadata in a private scratch directory, never a Git checkout or executable file.
async fn materialize_marketplace_index(tree: &SourceTree) -> Result<tempfile::TempDir, E> {
    let temp = tempfile::tempdir().map_err(|_| E::Unavailable)?;
    for path in tree
        .paths()
        .filter(|path| path.ends_with(".json") || path.ends_with("SKILL.md"))
    {
        let file = temp.path().join(path);
        tokio::fs::create_dir_all(file.parent().ok_or(E::UnsafePath)?)
            .await
            .map_err(|_| E::Unavailable)?;
        tokio::fs::write(file, tree.file(path).ok_or(E::InvalidPack)?)
            .await
            .map_err(|_| E::Unavailable)?;
    }
    Ok(temp)
}

fn clawhub_download_url(version: &ClawHubVersion) -> Url {
    let mut url = Url::parse("https://clawhub.ai/api/v1/download").expect("fixed URL");
    url.query_pairs_mut()
        .append_pair("ownerHandle", &version.owner)
        .append_pair("slug", &version.slug)
        .append_pair("version", &version.version);
    url
}

async fn clawhub_latest(owner: &str, slug: &str) -> Result<String, E> {
    let mut url = Url::parse("https://clawhub.ai/api/v1/skills/").expect("fixed URL");
    url.path_segments_mut()
        .expect("hierarchical URL")
        .pop_if_empty()
        .push(slug);
    url.query_pairs_mut().append_pair("ownerHandle", owner);
    let value: serde_json::Value =
        serde_json::from_slice(&download(&url, 512 * 1024).await?).map_err(|_| E::InvalidPack)?;
    let version = value["latestVersion"]["version"]
        .as_str()
        .ok_or(E::InvalidPack)?
        .to_owned();
    RequestedSelector::ClawHub {
        owner: owner.into(),
        slug: slug.into(),
        version: PackageRequest::Exact {
            version: version.clone(),
        },
    }
    .validate()
    .map_err(|_| E::InvalidPack)?;
    Ok(version)
}

pub(super) async fn marketplace_root(
    app: &AppState,
    id: &str,
) -> Result<(market::ExtensionsMarketplaceSource, PathBuf), E> {
    let definition = marketplace_definition(app, id).await?;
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

struct SourceAuth {
    username: String,
    token: String,
}

async fn configured_auth(app: &AppState, url: &Url) -> Result<Option<SourceAuth>, E> {
    // Exact source URL keys, not host-wide credentials, ambient Git helpers, or URL userinfo.
    let path = if app.gcx.cmdline.secrets_yaml.is_empty() {
        app.paths.config_dir.join("secrets.yaml")
    } else {
        crate::files_correction::canonical_path(&app.gcx.cmdline.secrets_yaml)
    };
    let Ok(file) = tokio::fs::File::open(path).await else {
        return Ok(None);
    };
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    file.take(256 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| E::Unavailable)?;
    if bytes.len() > 256 * 1024 {
        return Err(E::LimitExceeded);
    }
    let secrets: BTreeMap<String, serde_yaml::Value> =
        serde_yaml::from_slice(&bytes).map_err(|_| E::Unavailable)?;
    let key = |prefix: &str| format!("{prefix}{}", url.as_str());
    let Some(token) = secrets
        .get(&key("skill_source_token:"))
        .and_then(|s| s.as_str())
    else {
        return Ok(None);
    };
    let username = secrets
        .get(&key("skill_source_user:"))
        .and_then(|s| s.as_str())
        .unwrap_or("oauth2");
    if token.is_empty()
        || username.is_empty()
        || token.len() > 4096
        || username.len() > 256
        || token.chars().chain(username.chars()).any(char::is_control)
        || username.contains(':')
    {
        return Err(E::NotAllowed);
    }
    Ok(Some(SourceAuth {
        username: username.into(),
        token: token.into(),
    }))
}

fn redirect_target(current: &Url, location: &str, credentialed: bool) -> Result<Url, E> {
    // A redirect never expands source authority, especially for authenticated requests.
    if credentialed
        || location.contains(['\\', '@'])
        || location.chars().any(char::is_control)
        || location.split('/').any(|part| {
            matches!(
                part.to_ascii_lowercase().replace("%2e", ".").as_str(),
                "." | ".."
            )
        })
    {
        return Err(E::NotAllowed);
    }
    let next = current.join(location).map_err(|_| E::NotAllowed)?;
    let next = pack::https_url(next.as_str()).map_err(|_| E::NotAllowed)?;
    if next.origin() != current.origin() {
        return Err(E::NotAllowed);
    }
    Ok(next)
}

async fn get_response(
    url: &Url,
    auth: Option<&SourceAuth>,
    follow: bool,
) -> Result<reqwest::Response, E> {
    let mut current = url.clone();
    for step in 0..=3 {
        let addrs = public_addresses(&current).await?;
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .referer(false)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(12))
            .resolve_to_addrs(current.host_str().ok_or(E::NotAllowed)?, &addrs)
            .build()
            .map_err(|_| E::Unavailable)?;
        let mut request = client.get(current.clone());
        if let Some(auth) = auth {
            request = request.basic_auth(&auth.username, Some(&auth.token));
        }
        let response = request.send().await.map_err(|_| E::Unavailable)?;
        if response.status().is_redirection() {
            if !follow || step == 3 {
                return Err(E::NotAllowed);
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(E::NotAllowed)?;
            current = redirect_target(&current, location, auth.is_some())?;
        } else {
            return Ok(response);
        }
    }
    Err(E::NotAllowed)
}

async fn download(url: &Url, max_bytes: usize) -> Result<Vec<u8>, E> {
    download_with_auth(url, max_bytes, None).await
}

async fn download_with_auth(
    url: &Url,
    max_bytes: usize,
    auth: Option<&SourceAuth>,
) -> Result<Vec<u8>, E> {
    let mut response = get_response(url, auth, url.query().is_none()).await?;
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

async fn is_smart_git(url: &Url, auth: Option<&SourceAuth>) -> Result<bool, E> {
    let mut probe = url.clone();
    probe
        .path_segments_mut()
        .map_err(|_| E::InvalidSource)?
        .pop_if_empty()
        .extend(["info", "refs"]);
    probe.set_query(Some("service=git-upload-pack"));
    let response = get_response(&probe, auth, false).await?;
    Ok(response.status() == reqwest::StatusCode::OK
        && response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|s| s.to_str().ok())
            .is_some_and(|mime| {
                mime.split(';').next() == Some("application/x-git-upload-pack-advertisement")
            }))
}

fn direct_tree(bytes: Vec<u8>, subdir: &str) -> Result<SourceTree, E> {
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return zip_tree(bytes, subdir);
    }
    if !bytes.starts_with(b"---\n") && !bytes.starts_with(b"---\r\n") {
        return Err(E::DirectPackRequired);
    }
    if !subdir.is_empty() {
        return Err(E::NotFound);
    }
    let mut tree = SourceTree::default();
    tree.insert("SKILL.md".into(), bytes)?;
    Ok(tree)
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
        let authority = format!(
            "{}:{}",
            url.host_str().ok_or(E::NotAllowed)?,
            url.port_or_known_default().ok_or(E::NotAllowed)?
        );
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

async fn fetch_git(
    repo: Url,
    git_ref: Option<String>,
    path: String,
    auth: Option<SourceAuth>,
) -> Result<(SourceTree, String, String), E> {
    let addresses = public_addresses(&repo).await?;
    let proxy = GitTunnel::bind(&repo, addresses).await?;
    let proxy_address = proxy.url.clone();
    tokio::time::timeout(
        Duration::from_secs(15),
        tokio::task::spawn_blocking(move || git_tree(repo, git_ref, &path, &proxy_address, auth)),
    )
    .await
    .map_err(|_| E::Unavailable)?
    .map_err(|_| E::Unavailable)?
}

fn skill_git_remote<'repo>(
    repo: &'repo git2::Repository,
    url: &Url,
) -> Result<git2::Remote<'repo>, E> {
    // The URL was already approved and DNS-checked. Do not let ambient Git
    // configuration rewrite it or supply unapproved transport settings.
    let empty_config = repo.path().join("refact-empty-config");
    std::fs::File::create_new(&empty_config).map_err(|_| E::Unavailable)?;
    let mut config = repo.config().map_err(|_| E::Unavailable)?;
    for level in [
        git2::ConfigLevel::ProgramData,
        git2::ConfigLevel::System,
        git2::ConfigLevel::XDG,
        git2::ConfigLevel::Global,
    ] {
        config
            .add_file(&empty_config, level, true)
            .map_err(|_| E::Unavailable)?;
    }
    config
        .open_level(git2::ConfigLevel::Local)
        .and_then(|mut local| local.set_bool("http.sslVerify", true))
        .map_err(|_| E::Unavailable)?;
    let remote = repo
        .remote_anonymous(url.as_str())
        .map_err(|_| E::Unavailable)?;
    if remote.url() != Some(url.as_str()) {
        return Err(E::NotAllowed);
    }
    Ok(remote)
}

fn git_tree(
    url: Url,
    git_ref: Option<String>,
    subdir: &str,
    proxy: &str,
    auth: Option<SourceAuth>,
) -> Result<(SourceTree, String, String), E> {
    let _slot = GIT_LANES.try_acquire().map_err(|_| E::Unavailable)?;
    let start = std::time::Instant::now();
    let temporary = tempfile::tempdir().map_err(|_| E::Unavailable)?;
    let mut init = git2::RepositoryInitOptions::new();
    init.bare(true).external_template(false);
    let repo = git2::Repository::init_opts(temporary.path(), &init).map_err(|_| E::Unavailable)?;
    let mut remote = skill_git_remote(&repo, &url)?;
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
    let mut tried = false;
    callbacks.credentials(|target, _, allowed| {
        if !tried
            && pack::https_url(target).ok().as_ref() == Some(&url)
            && allowed.contains(git2::CredentialType::USER_PASS_PLAINTEXT)
        {
            tried = true;
            if let Some(auth) = &auth {
                return git2::Cred::userpass_plaintext(&auth.username, &auth.token);
            }
        }
        Err(git2::Error::from_str(
            "no matching skill source credentials",
        ))
    });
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
    let fetched = refs.into_iter().find(|r| {
        remote
            .fetch(
                &[format!("+{r}:refs/refact/pack")],
                Some(&mut options),
                None,
            )
            .is_ok()
    });
    drop(options);
    let Some(fetched) = fetched else {
        return Err(if exceeded {
            E::LimitExceeded
        } else {
            E::Unavailable
        });
    };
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
    let commit = commit.id().to_string();
    let fetched = if fetched.len() == 40 && fetched.bytes().all(|x| x.is_ascii_hexdigit()) {
        commit.clone()
    } else {
        fetched
    };
    Ok((tree, commit, fetched))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn skill_git_remote_ignores_ambient_url_rewrites() {
        let temporary = tempfile::tempdir().unwrap();
        let mut init = git2::RepositoryInitOptions::new();
        init.bare(true).external_template(false);
        let repo = git2::Repository::init_opts(temporary.path().join("repo"), &init).unwrap();
        let ambient_path = temporary.path().join("gitconfig");
        let approved = Url::parse("https://github.com/example/skills").unwrap();
        let rewritten = "https://mirror.example/skills";
        assert_ne!(approved.as_str(), rewritten);
        let key = format!("url.{rewritten}.insteadOf");
        let mut ambient = git2::Config::open(&ambient_path).unwrap();
        ambient.set_str(&key, approved.as_str()).unwrap();
        ambient.set_bool("http.sslVerify", false).unwrap();
        repo.config()
            .unwrap()
            .add_file(&ambient_path, git2::ConfigLevel::Global, true)
            .unwrap();

        let ordinary_remote = repo.remote_anonymous(approved.as_str()).unwrap();
        assert_eq!(ordinary_remote.url(), Some(rewritten));
        let skill_remote = skill_git_remote(&repo, &approved).unwrap();
        assert_eq!(skill_remote.url(), Some(approved.as_str()));
        assert!(repo.config().unwrap().get_bool("http.sslVerify").unwrap());
        assert!(!ambient.get_bool("http.sslVerify").unwrap());
        assert_eq!(
            git2::Config::open(&ambient_path)
                .unwrap()
                .get_string(&key)
                .unwrap(),
            approved.as_str()
        );
    }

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
    fn direct_response_sniffs_content_without_crawling() {
        let body = b"---\nname: notes\ndescription: Format meeting notes\n---\n[companion](scripts/run.sh)";
        for bytes in [body.to_vec(), zip_bytes("notes/SKILL.md", body)] {
            let tree = direct_tree(bytes, "").unwrap();
            let packs =
                pack::resolve_tree(tree, "https://any-origin.example/download", None).unwrap();
            assert_eq!(packs.len(), 1);
            assert_eq!(packs[0].files.len(), 1);
            assert_eq!(packs[0].files["SKILL.md"], body);
        }
        assert!(matches!(
            direct_tree(b"<html><a href='/notes.zip'>Pack</a></html>".to_vec(), ""),
            Err(E::DirectPackRequired)
        ));
        let tree = direct_tree(b"---\nname: notes\n---\nnot compliant".to_vec(), "").unwrap();
        assert!(pack::resolve_tree(tree, "fixture", None).is_err());
    }

    #[test]
    fn redirects_cannot_expand_network_or_credential_authority() {
        let origin = Url::parse("https://files.example/serve").unwrap();
        assert_eq!(
            redirect_target(&origin, "/pack", false).unwrap().as_str(),
            "https://files.example/pack"
        );
        for location in [
            "http://files.example/pack",
            "//other.example/pack",
            "https://127.0.0.1/pack",
            "/../pack",
            "/%2e%2e/pack",
            "/pack?token=secret",
        ] {
            assert_eq!(
                redirect_target(&origin, location, false),
                Err(E::NotAllowed)
            );
        }
        assert_eq!(redirect_target(&origin, "/pack", true), Err(E::NotAllowed));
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
