use std::path::{Path, PathBuf};

use refact_self_update::build_preview::{self, LocalBuildPreview};
use refact_self_update::public_release::{exact_version, PublicReleaseError, ReqwestPublicTransport};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateTarget {
    Daemon,
    Engine,
    All,
}

impl TryFrom<&str> for UpdateTarget {
    type Error = String;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "daemon" => Ok(Self::Daemon),
            "engine" => Ok(Self::Engine),
            "all" => Ok(Self::All),
            _ => Err("update target must be daemon, engine, or all".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateSource {
    Version(String),
    Local(PathBuf),
}

impl TryFrom<String> for UpdateSource {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let version = value.strip_prefix('v').unwrap_or(&value);
        if exact_version::is_exact_version(version) {
            return Ok(Self::Version(version.to_owned()));
        }
        if Path::new(&value).is_absolute()
            || ["./", "../", ".\\", "..\\"]
                .iter()
                .any(|p| value.starts_with(p))
        {
            return Ok(Self::Local(value.into()));
        }
        Err("expected an exact version or an absolute or ./relative local build path".into())
    }
}

#[derive(Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum CandidatePreview {
    Release(exact_version::ReleasePreview),
    Local(LocalBuildPreview),
}

impl CandidatePreview {
    pub fn host_available(&self) -> bool {
        match self {
            Self::Release(report) => report.host_available,
            Self::Local(report) => report.host_matches,
        }
    }
}

pub async fn inspect(source: UpdateSource) -> Result<CandidatePreview, String> {
    match source {
        UpdateSource::Local(path) => {
            tokio::task::spawn_blocking(move || build_preview::preview(&path))
                .await
                .map_err(|error| format!("could not inspect local build: {error}"))?
                .map(CandidatePreview::Local)
        }
        UpdateSource::Version(version) => {
            let transport = ReqwestPublicTransport::new().map_err(release_error)?;
            exact_version::preview(&transport, &version, build_preview::host_target()?)
                .await
                .map(CandidatePreview::Release)
                .map_err(release_error)
        }
    }
}

pub(super) fn release_error(error: PublicReleaseError) -> String {
    match error {
        PublicReleaseError::Rejected(message) => message,
        other => format!("GitHub release lookup failed: {other:?}"),
    }
}
