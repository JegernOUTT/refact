use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use refact_self_update::build_preview::{self, LocalBuildPreview};
use refact_self_update::public_release::{exact_version, ReqwestPublicTransport};
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, TempPath};

use super::runtime_coordinator::{prepare_directory, validate_directory};
use super::update_preview::{release_error, CandidatePreview, UpdateSource};

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    pub version: String,
    pub sha256: String,
    pub direct: bool,
    #[serde(default)]
    pub worker_https: bool,
}

fn component_dir(daemon_dir: &Path) -> PathBuf {
    daemon_dir.join("installed-engine")
}

fn executable(dir: &Path, digest: &str) -> PathBuf {
    let suffix = std::env::consts::EXE_SUFFIX;
    dir.join(format!("engine-{digest}{suffix}"))
}

pub(super) fn selected(daemon_dir: &Path) -> Result<Option<(PathBuf, Selection)>, String> {
    let dir = component_dir(daemon_dir);
    let receipt = dir.join("selected.json");
    let metadata = match fs::symlink_metadata(&receipt) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("inspect engine selection: {error}")),
    };
    validate_directory(&dir, true)?;
    if !metadata.is_file() || metadata.len() > 4096 {
        return Err("invalid installed engine selection file".into());
    }
    let mut bytes = Vec::new();
    File::open(receipt)
        .and_then(|file| file.take(4097).read_to_end(&mut bytes))
        .map_err(|error| format!("read engine selection: {error}"))?;
    if bytes.len() > 4096 {
        return Err("oversized installed engine selection file".into());
    }
    let selection: Selection = serde_json::from_slice(&bytes)
        .map_err(|error| format!("decode engine selection: {error}"))?;
    if selection.sha256.len() != 64
        || !selection
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !exact_version::is_exact_version(&selection.version)
    {
        return Err("invalid installed engine identity".into());
    }
    let path = executable(&dir, &selection.sha256);
    if !fs::symlink_metadata(&path)
        .map_err(|e| format!("selected engine is unavailable: {e}"))?
        .is_file()
    {
        return Err("selected engine is not a regular file".into());
    }
    Ok(Some((path, selection)))
}

pub(super) enum PreparedEngine {
    Local(PathBuf, LocalBuildPreview),
    Release(exact_version::PreparedRelease),
}

#[derive(Default)]
pub(super) struct Approval(Option<(uuid::Uuid, Instant, PreparedEngine)>);

impl Approval {
    pub fn prepare(&mut self, engine: PreparedEngine) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        self.0 = Some((id, Instant::now() + Duration::from_secs(120), engine));
        id
    }

    pub fn take(&mut self, id: uuid::Uuid) -> Result<PreparedEngine, String> {
        if !self
            .0
            .as_ref()
            .is_some_and(|(current, expires, _)| *current == id && Instant::now() < *expires)
        {
            return Err("engine approval is stale or invalid; prepare again".into());
        }
        self.0
            .take()
            .map(|(_, _, prepared)| prepared)
            .ok_or_else(|| "approval is unavailable".into())
    }

    pub fn clear(&mut self) {
        self.0 = None;
    }
}

impl PreparedEngine {
    pub async fn prepare(source: UpdateSource) -> Result<Self, String> {
        match source {
            UpdateSource::Local(path) => tokio::task::spawn_blocking(move || {
                let report = build_preview::preview(&path)?;
                Ok(Self::Local(path, report))
            })
            .await
            .map_err(|error| format!("could not inspect local build: {error}"))?,
            UpdateSource::Version(version) => {
                let transport = ReqwestPublicTransport::new().map_err(release_error)?;
                exact_version::prepare(&transport, &version, build_preview::host_target()?)
                    .await
                    .map(Self::Release)
                    .map_err(release_error)
            }
        }
    }

    pub fn preview(&self) -> CandidatePreview {
        match self {
            Self::Local(_, report) => CandidatePreview::Local(report.clone()),
            Self::Release(release) => CandidatePreview::Release(release.preview().clone()),
        }
    }

    pub async fn stage(self, daemon_dir: &Path) -> Result<StagedEngine, String> {
        let dir = component_dir(daemon_dir);
        prepare_directory(&dir, true)?;
        let (candidate, info, direct) = match self {
            Self::Local(path, approved) => tokio::task::spawn_blocking(move || {
                let mut temp = temporary(&dir)?;
                let info = build_preview::copy_with_preview(&path, temp.as_file_mut())?;
                if info.sha256 != approved.sha256
                    || info.build != approved.build
                    || !info.host_matches
                {
                    return Err(
                        "local build changed since approval or targets another platform".into(),
                    );
                }
                let direct = path.file_name().is_some_and(|name| {
                    name == format!("refact-lsp{}", std::env::consts::EXE_SUFFIX).as_str()
                });
                Ok::<_, String>((temp, info, direct))
            })
            .await
            .map_err(|e| format!("copy candidate: {e}"))??,
            Self::Release(release) => {
                let transport = ReqwestPublicTransport::new().map_err(release_error)?;
                let version = release.preview().version.clone();
                let binary = release
                    .download_binary(&transport)
                    .await
                    .map_err(release_error)?;
                tokio::task::spawn_blocking(move || {
                    let mut temp = temporary(&dir)?;
                    temp.write_all(&binary)
                        .map_err(|e| format!("write release candidate: {e}"))?;
                    let info = build_preview::preview(temp.path())?;
                    if info.build.version != version || !info.host_matches {
                        return Err(
                            "release executable does not match approved version and target".into(),
                        );
                    }
                    Ok::<_, String>((temp, info, false))
                })
                .await
                .map_err(|e| format!("stage release candidate: {e}"))??
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            candidate
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o500))
                .map_err(|e| e.to_string())?;
        }
        candidate.as_file().sync_all().map_err(|e| e.to_string())?;
        let candidate = candidate.into_temp_path();
        probe(&candidate, direct).await?;
        Ok(StagedEngine {
            candidate,
            selection: Selection {
                version: info.build.version,
                sha256: info.sha256,
                direct,
                worker_https: true,
            },
        })
    }
}

fn temporary(dir: &Path) -> Result<NamedTempFile, String> {
    tempfile::Builder::new()
        .prefix(".candidate-")
        .suffix(std::env::consts::EXE_SUFFIX)
        .tempfile_in(dir)
        .map_err(|e| format!("create private engine candidate: {e}"))
}

async fn probe(path: &Path, direct: bool) -> Result<(), String> {
    let mut command = tokio::process::Command::new(path);
    if !direct {
        command.arg("worker");
    }
    command
        .arg("--help")
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|e| format!("start engine compatibility probe: {e}"))?;
    let stdout = child.stdout.take().ok_or("worker probe has no stdout")?;
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        use tokio::io::AsyncReadExt;
        let mut output = Vec::new();
        stdout
            .take(32769)
            .read_to_end(&mut output)
            .await
            .map_err(|e| e.to_string())?;
        if output.len() > 32768 {
            return Err("worker probe output exceeded limit".into());
        }
        let exit = child.wait().await.map_err(|e| e.to_string())?;
        let help = String::from_utf8_lossy(&output);
        let supported = [
            "--workspace-folder",
            "--http-port",
            "--http-host",
            "--lsp-port",
            "--ping-message",
            "--project-id",
            "--daemon-endpoint",
            "--logs-to-file",
            "--ast",
            "--ast-max-files",
        ];
        if !exit.success()
            || !supported
                .iter()
                .all(|flag| help.split_whitespace().any(|word| word == *flag))
        {
            return Err("candidate does not support the daemon's worker launch options".into());
        }
        if !help.contains("refact-worker-https-v1") {
            return Err("candidate lacks verified daemon-worker HTTPS support; install an updated Refact worker".into());
        }
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => Ok(()),
        failure => {
            if let Err(error) = child.kill().await {
                return Err(format!("could not reap compatibility probe: {error}"));
            }
            failure.map_err(|_| "engine compatibility probe timed out".to_string())?
        }
    }
}

pub(super) struct StagedEngine {
    candidate: TempPath,
    selection: Selection,
}

impl StagedEngine {
    pub fn publish(self, daemon_dir: &Path) -> Result<Selection, String> {
        let dir = component_dir(daemon_dir);
        validate_directory(&dir, true)?;
        let destination = executable(&dir, &self.selection.sha256);
        match self.candidate.persist_noclobber(&destination) {
            Ok(_) => (),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing = build_preview::preview(&destination)?;
                if existing.sha256 != self.selection.sha256 {
                    return Err("existing engine artifact failed checksum verification".into());
                }
            }
            Err(error) => return Err(format!("publish engine executable: {error}")),
        }
        #[cfg(unix)]
        File::open(&dir)
            .and_then(|file| file.sync_all())
            .map_err(|e| format!("sync engine directory: {e}"))?;
        let mut receipt = temporary(&dir)?;
        serde_json::to_writer(receipt.as_file_mut(), &self.selection).map_err(|e| e.to_string())?;
        receipt.as_file().sync_all().map_err(|e| e.to_string())?;
        receipt
            .persist(dir.join("selected.json"))
            .map_err(|e| format!("select engine executable: {e}"))?;
        #[cfg(unix)]
        File::open(&dir)
            .and_then(|file| file.sync_all())
            .map_err(|e| format!("engine selection published but sync failed: {e}"))?;
        Ok(self.selection)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fixture(path: &Path, version: &str, accepts_help: bool) {
        let script = if accepts_help {
            "#!/bin/sh\n[ \"$#\" -eq 1 ] && [ \"$1\" = --help ] || exit 7\nprintf '%s\\n' --workspace-folder --http-port --http-host --lsp-port --ping-message --project-id --daemon-endpoint --logs-to-file --ast --ast-max-files refact-worker-https-v1\nexit 0\n"
        } else {
            "#!/bin/sh\nprintf '%s\\n' --http-port\nexit 0\n"
        };
        let mut bytes = script.as_bytes().to_vec();
        bytes.extend_from_slice(b"\0REFACT_BUILD_INFO_V1\0");
        bytes.extend(
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1, "version": version,
                "source_sha": "e".repeat(40), "target": build_preview::host_target().unwrap()
            }))
            .unwrap(),
        );
        bytes.extend_from_slice(b"\0END_REFACT_BUILD_INFO\0");
        fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn engine_update_keeps_daemon_and_previous_selection_on_changed_or_incompatible_build() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let daemon = path.join("refact");
        fs::write(&daemon, b"original daemon").unwrap();
        let local = path.join("refact-lsp");
        fixture(&local, "8.8.0", true);
        let mut approval = Approval::default();
        let prepared = PreparedEngine::prepare(UpdateSource::Local(local.clone()))
            .await
            .unwrap();
        let token = approval.prepare(prepared);
        assert!(selected(&path).unwrap().is_none());
        assert!(approval.take(uuid::Uuid::new_v4()).is_err());
        let staged = approval.take(token).unwrap().stage(&path).await.unwrap();
        assert!(approval.take(token).is_err());
        assert!(selected(&path).unwrap().is_none());
        let installed = staged.publish(&path).unwrap();
        assert!(installed.worker_https);
        let old = path.join("old-engine");
        fs::write(&old,"#!/bin/sh\necho --workspace-folder --http-port --http-host --lsp-port --ping-message --project-id --daemon-endpoint --logs-to-file --ast --ast-max-files\n").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(probe(&old, true).await.unwrap_err().contains("HTTPS"));
        let (installed_path, selection) = selected(&path).unwrap().unwrap();
        assert_eq!(selection, installed);
        assert_eq!(selection.version, "8.8.0");
        assert!(selection.direct);
        assert_eq!(
            fs::read(&installed_path).unwrap(),
            fs::read(&local).unwrap()
        );
        assert_eq!(fs::read(&daemon).unwrap(), b"original daemon");

        let prepared = PreparedEngine::prepare(UpdateSource::Local(local.clone()))
            .await
            .unwrap();
        fixture(&local, "8.8.1", true);
        assert!(
            matches!(prepared.stage(&path).await, Err(e) if e.contains("changed since approval"))
        );
        fixture(&local, "8.9.0", false);
        let prepared = PreparedEngine::prepare(UpdateSource::Local(local))
            .await
            .unwrap();
        assert!(
            matches!(prepared.stage(&path).await, Err(e) if e.contains("worker launch options"))
        );
        assert_eq!(
            selected(&path).unwrap().unwrap(),
            (installed_path, installed)
        );
        assert_eq!(fs::read(&daemon).unwrap(), b"original daemon");
    }
}
