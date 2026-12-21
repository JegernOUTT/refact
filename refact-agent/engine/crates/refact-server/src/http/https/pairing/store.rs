use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{now_ms, token_matches, DEVICE_LIFETIME, MAX_DEVICES};
use super::super::certificate::private_file;
use crate::host::lock;

type Sessions = HashMap<String, CancellationToken>;

#[derive(Clone)]
pub(super) struct Store {
    path: Arc<PathBuf>,
    active: Arc<tokio::sync::Mutex<Sessions>>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub paired_at_ms: u64,
    pub last_seen_ms: Option<u64>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Device {
    info: DeviceInfo,
    digest: String,
}

impl Device {
    fn expires_at_ms(&self) -> u64 {
        self.info
            .paired_at_ms
            .saturating_add(DEVICE_LIFETIME.as_millis() as u64)
    }
}

pub(super) struct Session {
    pub id: String,
    pub expires_at_ms: u64,
    pub revoked: CancellationToken,
}

fn load(path: &Path) -> io::Result<Vec<Device>> {
    if !private_file(path)? {
        return Ok(Vec::new());
    }
    let file = File::open(path)?;
    const MAX_BYTES: u64 = 128 * 1024;
    if file.metadata()?.len() > MAX_BYTES {
        return Err(io::Error::other("Device store is too large"));
    }
    let devices: Vec<Device> = serde_json::from_reader(BufReader::new(file.take(MAX_BYTES)))?;
    if devices.len() > MAX_DEVICES
        || devices.iter().enumerate().any(|(i, device)| {
            uuid::Uuid::parse_str(&device.info.id).is_err()
                || device.digest.len() != 64
                || devices[..i]
                    .iter()
                    .any(|d| d.info.id == device.info.id || d.digest == device.digest)
        })
    {
        return Err(io::Error::other("Invalid device store"));
    }
    Ok(devices)
}

fn save(path: &Path, devices: &[Device]) -> io::Result<()> {
    let dir = path.parent().expect("device file has parent");
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, devices)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

impl Store {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path: Arc::new(path),
            active: Arc::default(),
        }
    }

    // Re-read under a separate lock file so concurrent writers cannot restore revoked credentials.
    async fn transaction<T: Send + 'static>(
        &self,
        edit: impl FnOnce(&mut Vec<Device>, &mut Sessions) -> io::Result<T> + Send + 'static,
    ) -> Result<T, String> {
        let mut active = self.active.clone().lock_owned().await;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> io::Result<T> {
            if !path
                .parent()
                .expect("device file has parent")
                .symlink_metadata()?
                .is_dir()
            {
                return Err(io::Error::other("Invalid device storage directory"));
            }
            let mut lock = lock::open_lock(&path.with_extension("lock"))?;
            let _file_guard = lock::lock_blocking(&mut lock)?;
            let mut devices = load(&path)?;
            let before = devices.clone();
            let now = now_ms();
            devices.retain(|device| now < device.expires_at_ms());
            let result = edit(&mut devices, &mut active)?;
            active.retain(|id, token| {
                let present = devices.iter().any(|d| d.info.id == *id);
                if !present {
                    token.cancel();
                }
                present
            });
            if devices != before {
                save(&path, &devices)?;
            }
            Ok(result)
        })
        .await
        .map_err(|_| "Device storage task failed".to_string())?
        .map_err(|e| format!("Device storage: {e}"))
    }

    pub(super) async fn list(&self) -> Result<Vec<DeviceInfo>, String> {
        // The network settings are also available before HTTPS has ever been enabled.
        if !tokio::fs::try_exists(self.path.parent().expect("device file has parent"))
            .await
            .map_err(|e| format!("Device storage: {e}"))?
        {
            return Ok(Vec::new());
        }
        self.transaction(|devices, _| Ok(devices.iter().map(|d| d.info.clone()).collect()))
            .await
    }

    pub(super) async fn add(&self, info: DeviceInfo, digest: String) -> Result<(), String> {
        self.transaction(move |devices, _| {
            if devices.len() >= MAX_DEVICES
                || devices
                    .iter()
                    .any(|d| d.info.id == info.id || d.digest == digest)
            {
                return Err(io::Error::other("Cannot add device"));
            }
            devices.push(Device {
                info,
                digest,
            });
            Ok(())
        })
        .await
    }

    pub(super) async fn revoke(&self, id: String) -> Result<(), String> {
        self.transaction(move |devices, _| {
            let index = devices
                .iter()
                .position(|d| d.info.id == id)
                .ok_or_else(|| io::Error::other("Device not found"))?;
            devices.remove(index);
            Ok(())
        })
        .await
    }

    pub(super) async fn authenticate(&self, hash: String) -> Result<Option<Session>, String> {
        self.transaction(move |devices, active| {
            let Some(device) = devices.iter_mut().find(|d| token_matches(&hash, &d.digest)) else {
                return Ok(None);
            };
            let now = now_ms();
            if device
                .info
                .last_seen_ms
                .is_none_or(|last| now.saturating_sub(last) >= 60_000)
            {
                device.info.last_seen_ms = Some(now);
            }
            let id = device.info.id.clone();
            let revoked = active.entry(id.clone()).or_default().clone();
            Ok(Some(Session {
                id,
                expires_at_ms: device.expires_at_ms(),
                revoked,
            }))
        })
        .await
    }
}
