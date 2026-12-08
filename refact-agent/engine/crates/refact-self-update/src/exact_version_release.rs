use super::{
    api, asset, check, fetch, repository, segment, Asset, PublicReleaseError, PublicTransport,
    Release, Repo, Result, BASE,
};
use crate::runtime_artifact::MAX_ARCHIVE_BYTES;
use crate::runtime_manifest::{digest, native_target, version};
use serde::Serialize;
use sha2::{Digest, Sha256};

const PUBLISHED_TARGETS: &[&str] = &[
    "aarch64-apple-darwin",
    "aarch64-pc-windows-msvc",
    "aarch64-unknown-linux-gnu",
    "i686-pc-windows-msvc",
    "x86_64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
];

#[derive(Debug, Clone, Serialize)]
pub struct ReleasePreview {
    pub version: String,
    pub tag: String,
    pub url: String,
    pub published_at: Option<String>,
    pub prerelease: bool,
    pub manifest_available: bool,
    pub host_target: String,
    pub host_available: bool,
    pub all_published_targets_available: bool,
    pub platforms: Vec<PlatformPreview>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlatformPreview {
    pub target: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub checksum_sidecar_available: bool,
    pub available: bool,
}

#[derive(Debug)]
pub struct PreparedRelease {
    preview: ReleasePreview,
    archive: Option<PreparedAsset>,
    sidecar: Option<PreparedAsset>,
}

#[derive(Debug)]
struct PreparedAsset {
    id: u64,
    size: u64,
    name: String,
    sha256: Option<String>,
}

impl From<&Asset> for PreparedAsset {
    fn from(asset: &Asset) -> Self {
        Self {
            id: asset.id,
            size: asset.size,
            name: asset.name.clone(),
            sha256: asset_sha256(asset).map(str::to_owned),
        }
    }
}

pub async fn preview(
    transport: &impl PublicTransport,
    requested_version: &str,
    host_target: &str,
) -> Result<ReleasePreview> {
    Ok(prepare(transport, requested_version, host_target)
        .await?
        .preview)
}

pub async fn prepare(
    transport: &impl PublicTransport,
    requested_version: &str,
    host_target: &str,
) -> Result<PreparedRelease> {
    check(
        is_exact_version(requested_version),
        "expected an exact Refact version",
    )?;
    check(native_target(host_target), "unsupported host target")?;
    let tag = crate::default_release_tag(requested_version);
    let repo: Repo = api(transport, "").await?;
    check(repo.valid(), "repository identity mismatch")?;
    let release: Release = api(transport, &format!("releases/tags/{}", segment(&tag)))
        .await
        .map_err(|error| match error {
            PublicReleaseError::Rejected(message) => PublicReleaseError::Rejected(format!(
                "could not read exact release {tag}: {message}"
            )),
            error => error,
        })?;
    check(
        release.id > 0 && release.tag_name == tag && !release.draft,
        "release is not the exact published tag",
    )?;

    let mut targets = PUBLISHED_TARGETS.to_vec();
    let intel_mac = "x86_64-apple-darwin";
    let intel_asset = crate::release_asset_urls(&tag, requested_version, intel_mac);
    if host_target == intel_mac
        || release
            .assets
            .iter()
            .any(|a| a.name == intel_asset.archive_name)
    {
        targets.push(intel_mac);
    }
    let platforms: Vec<_> = targets
        .iter()
        .map(|&target| platform_preview(&release, requested_version, target))
        .collect();
    let host_available = platforms
        .iter()
        .any(|p| p.target == host_target && p.available);
    let all_published_targets_available = platforms[..PUBLISHED_TARGETS.len()]
        .iter()
        .all(|p| p.available);
    let manifest_available = asset(&release, super::MANIFEST_NAME).is_ok();
    let host_names = crate::release_asset_urls(&tag, requested_version, host_target);
    let archive = asset(&release, &host_names.archive_name)
        .ok()
        .filter(|file| file.size <= MAX_ARCHIVE_BYTES)
        .map(PreparedAsset::from);
    let sidecar = asset(&release, &host_names.sha256_name)
        .ok()
        .filter(|file| file.size <= 4096)
        .map(PreparedAsset::from);
    let repo = repository();
    let preview = ReleasePreview {
        version: requested_version.to_owned(),
        url: format!(
            "https://github.com/{}/{}/releases/tag/{tag}",
            repo.owner, repo.name
        ),
        tag,
        published_at: release.published_at,
        prerelease: release.prerelease,
        manifest_available,
        host_target: host_target.to_owned(),
        host_available,
        all_published_targets_available,
        platforms,
    };
    Ok(PreparedRelease {
        preview,
        archive,
        sidecar,
    })
}

pub fn is_exact_version(requested_version: &str) -> bool {
    version(requested_version)
}

fn platform_preview(release: &Release, version: &str, target: &str) -> PlatformPreview {
    let names = crate::release_asset_urls(&release.tag_name, version, target);
    let archive = asset(release, &names.archive_name).ok();
    let size = archive.map(|asset| asset.size);
    let sha256 = archive.and_then(asset_sha256).map(str::to_owned);
    let checksum_sidecar_available =
        asset(release, &names.sha256_name).is_ok_and(|asset| asset.size <= 4096);
    PlatformPreview {
        target: target.to_owned(),
        size,
        available: size.is_some_and(|size| size <= MAX_ARCHIVE_BYTES)
            && (sha256.is_some() || checksum_sidecar_available),
        sha256,
        checksum_sidecar_available,
    }
}

fn asset_sha256(asset: &Asset) -> Option<&str> {
    asset
        .digest
        .as_deref()?
        .strip_prefix("sha256:")
        .filter(|value| digest(value, 64))
}

impl PreparedRelease {
    pub fn preview(&self) -> &ReleasePreview {
        &self.preview
    }

    pub async fn download_binary(self, transport: &impl PublicTransport) -> Result<Vec<u8>> {
        let target = self.preview.host_target.clone();
        let bytes = self.download_archive(transport).await?;
        crate::runtime_artifact::extract_release_binary(&bytes, &target).map_err(super::reject)
    }

    pub async fn download_archive(self, transport: &impl PublicTransport) -> Result<Vec<u8>> {
        let archive = self
            .archive
            .ok_or_else(|| super::reject("archive unavailable for this host"))?;
        let expected = match archive.sha256.as_deref() {
            Some(sha256) => sha256.to_owned(),
            None => {
                let sidecar = self
                    .sidecar
                    .ok_or_else(|| super::reject("archive has no checksum"))?;
                let bytes = download(transport, &sidecar).await?;
                parse_sidecar(&bytes, &archive.name)?
            }
        };
        let bytes = download(transport, &archive).await?;
        check(
            hex::encode(Sha256::digest(&bytes)) == expected,
            "archive checksum mismatch",
        )?;
        Ok(bytes)
    }
}

async fn download(transport: &impl PublicTransport, asset: &PreparedAsset) -> Result<Vec<u8>> {
    let url = format!("{BASE}/releases/assets/{}", asset.id);
    let bytes = fetch(transport, &url, true, asset.size as usize).await?;
    check(
        bytes.len() as u64 == asset.size,
        "release asset size changed",
    )?;
    if let Some(expected) = &asset.sha256 {
        check(
            hex::encode(Sha256::digest(&bytes)) == *expected,
            "release asset checksum changed",
        )?;
    }
    Ok(bytes)
}

fn parse_sidecar(bytes: &[u8], archive: &str) -> Result<String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| super::reject("non-UTF-8 archive checksum"))?;
    let mut words = text.split_ascii_whitespace();
    let sha256 = words.next().unwrap_or_default().to_ascii_lowercase();
    check(
        digest(&sha256, 64)
            && words
                .next()
                .is_some_and(|name| name.strip_prefix('*').unwrap_or(name) == archive)
            && words.next().is_none(),
        "archive checksum sidecar does not name the expected archive",
    )?;
    Ok(sha256)
}

#[cfg(test)]
mod tests {
    use super::super::{PublicResponse, ReadFuture, REPO_ID};
    use super::*;
    use serde_json::{json, Value};

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const PREVIEW: &str = "8.7.1-main-298-86d0dde2";

    struct MetadataOnly {
        version: &'static str,
        response: Option<Value>,
    }

    impl PublicTransport for MetadataOnly {
        fn get<'a>(&'a self, url: &'a str, asset: bool, _: usize) -> ReadFuture<'a> {
            Box::pin(async move {
                assert!(!asset, "preflight must not download any asset");
                let tag = segment(&format!("engine/v{}", self.version));
                let expected = format!("{BASE}/releases/tags/{tag}");
                let (status, body) = if url == BASE {
                    (
                        200,
                        json!({"id": REPO_ID, "full_name": "JegernOUTT/refact"}),
                    )
                } else {
                    assert_eq!(url, expected, "unexpected metadata request");
                    self.response.as_ref().map_or_else(
                        || (404, json!({"message": "Not Found"})),
                        |response| (200, response.clone()),
                    )
                };
                Ok(PublicResponse {
                    status,
                    location: None,
                    body: serde_json::to_vec(&body).unwrap(),
                })
            })
        }
    }

    fn file(id: u64, name: String, digest: Option<String>) -> Value {
        json!({"id": id, "name": name, "size": 256, "state": "uploaded", "digest": digest})
    }

    fn release(version: &str, prerelease: bool, assets: Vec<Value>) -> Value {
        json!({"id": 5, "tag_name": format!("engine/v{version}"), "draft": false,
            "prerelease": prerelease, "published_at": "2026-12-01T04:04:00Z", "assets": assets})
    }

    #[tokio::test]
    async fn exact_prerelease_reports_host_coverage_without_downloading() {
        let sha256 = "9".repeat(64);
        let host_archive = format!("refact-{PREVIEW}-{HOST}.tar.gz");
        let assets = vec![
            file(1, host_archive, Some(format!("sha256:{sha256}"))),
            file(2, "runtime-manifest.json".into(), None),
            file(
                3,
                format!("refact-{PREVIEW}-aarch64-apple-darwin.tar.gz"),
                None,
            ),
        ];
        let transport = MetadataOnly {
            version: PREVIEW,
            response: Some(release(PREVIEW, true, assets)),
        };
        let report = preview(&transport, PREVIEW, HOST).await.unwrap();
        assert_eq!(report.tag, format!("engine/v{PREVIEW}"));
        assert_eq!(report.published_at.as_deref(), Some("2026-12-01T04:04:00Z"));
        assert!(report.prerelease && report.manifest_available && report.host_available);
        assert!(!report.all_published_targets_available);
        let host = report.platforms.iter().find(|p| p.target == HOST).unwrap();
        assert_eq!(host.sha256.as_deref(), Some(sha256.as_str()));
        assert_eq!(host.size, Some(256));
        let mac = report
            .platforms
            .iter()
            .find(|p| p.target == "aarch64-apple-darwin")
            .unwrap();
        assert_eq!(mac.size, Some(256));
        assert!(
            !mac.available,
            "an archive without a checksum is not installable"
        );
    }

    #[tokio::test]
    async fn exact_stable_lookup_rejects_missing_or_substituted_tag() {
        let transport = MetadataOnly {
            version: "8.7.1",
            response: None,
        };
        assert_eq!(
            preview(&transport, "8.7.1", HOST).await.unwrap_err(),
            PublicReleaseError::Rejected(
                "could not read exact release engine/v8.7.1: public HTTP status 404".into()
            )
        );
        let wrong_tag = MetadataOnly {
            version: "8.7.1",
            response: Some(release(PREVIEW, true, vec![])),
        };
        assert_eq!(
            preview(&wrong_tag, "8.7.1", HOST).await.unwrap_err(),
            PublicReleaseError::Rejected("release is not the exact published tag".into())
        );
    }

    #[tokio::test]
    async fn stable_release_with_sidecars_reports_complete_matrix() {
        let version = "8.9.0";
        let assets = PUBLISHED_TARGETS
            .iter()
            .enumerate()
            .flat_map(|(i, target)| {
                let names = crate::release_asset_urls("engine/v8.9.0", version, target);
                [
                    file(i as u64 * 2 + 1, names.archive_name, None),
                    file(i as u64 * 2 + 2, names.sha256_name, None),
                ]
            })
            .collect();
        let transport = MetadataOnly {
            version,
            response: Some(release(version, false, assets)),
        };
        let report = preview(&transport, version, "x86_64-apple-darwin")
            .await
            .unwrap();
        assert!(!report.prerelease && !report.host_available);
        assert!(report.all_published_targets_available);
        let host = report
            .platforms
            .iter()
            .find(|p| p.target == report.host_target)
            .unwrap();
        assert_eq!(host.size, None);
    }

    struct PinnedAssets {
        archive: Vec<u8>,
        sidecar: Vec<u8>,
    }

    impl PublicTransport for PinnedAssets {
        fn get<'a>(&'a self, url: &'a str, asset: bool, cap: usize) -> ReadFuture<'a> {
            Box::pin(async move {
                assert!(asset, "downloading must not re-resolve the release tag");
                let body = match url.strip_prefix(BASE) {
                    Some("/releases/assets/12") => self.archive.clone(),
                    Some("/releases/assets/13") => self.sidecar.clone(),
                    _ => panic!("unexpected asset: {url}"),
                };
                assert_eq!(cap, body.len());
                Ok(PublicResponse {
                    status: 200,
                    location: None,
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn download_uses_prepared_asset_ids_and_rejects_same_size_changed_bytes() {
        let name = format!("refact-{PREVIEW}-{HOST}.tar.gz");
        let archive = b"approved archive".to_vec();
        let checksum = hex::encode(Sha256::digest(&archive));
        let sidecar = format!("{checksum}  {name}\n").into_bytes();
        let asset_meta = |id: u64, name: String, size: usize| json!({"id": id, "name": name, "size": size, "state": "uploaded"});
        let assets = vec![
            asset_meta(12, name.clone(), archive.len()),
            asset_meta(13, format!("{name}.sha256"), sidecar.len()),
        ];
        let metadata = MetadataOnly {
            version: PREVIEW,
            response: Some(release(PREVIEW, true, assets)),
        };
        let mut transport = PinnedAssets {
            archive: archive.clone(),
            sidecar,
        };
        let prepared = prepare(&metadata, PREVIEW, HOST).await.unwrap();
        assert_eq!(
            prepared.download_archive(&transport).await.unwrap(),
            archive
        );
        transport.archive[0] ^= 1;
        let prepared = prepare(&metadata, PREVIEW, HOST).await.unwrap();
        assert_eq!(
            prepared.download_archive(&transport).await.unwrap_err(),
            PublicReleaseError::Rejected("archive checksum mismatch".into())
        );
    }
}
