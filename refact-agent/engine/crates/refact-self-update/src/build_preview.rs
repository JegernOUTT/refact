use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::runtime_manifest::{digest, native_target, require, version, ContractResult};

const HEADER: &[u8] = b"\0REFACT_BUILD_INFO_V1\0";
const FOOTER: &[u8] = b"\0END_REFACT_BUILD_INFO\0";
const MAX_PAYLOAD: usize = 1024;
const OVERLAP: usize = HEADER.len() + MAX_PAYLOAD + FOOTER.len() - 1;
const MAX_BINARY_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildInfo {
    pub schema_version: u32,
    pub version: String,
    pub source_sha: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalBuildPreview {
    pub build: BuildInfo,
    pub size: u64,
    pub sha256: String,
    pub host_target: String,
    pub host_matches: bool,
}

pub fn host_target() -> ContractResult<&'static str> {
    crate::current_target_triple().ok_or_else(|| "unsupported Refact host target".into())
}

pub fn preview(path: &Path) -> ContractResult<LocalBuildPreview> {
    inspect_path(path, std::io::sink())
}

pub fn copy_with_preview(
    path: &Path,
    destination: impl Write,
) -> ContractResult<LocalBuildPreview> {
    inspect_path(path, destination)
}

fn inspect_path(path: &Path, destination: impl Write) -> ContractResult<LocalBuildPreview> {
    let metadata = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    require(
        metadata.is_file(),
        "local build must be a regular file, not a symlink",
    )?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let opened = file.metadata().map_err(|e| e.to_string())?;
    require(opened.is_file(), "local build must be a regular file")?;
    require(
        opened.len() <= MAX_BINARY_SIZE,
        "local build exceeds the 512 MiB limit",
    )?;
    let result = inspect_and_copy(file, host_target()?, destination)?;
    require(
        result.size == opened.len(),
        "local build changed size while reading",
    )?;
    Ok(result)
}

fn inspect_and_copy(
    mut reader: impl Read,
    host: &str,
    mut destination: impl Write,
) -> ContractResult<LocalBuildPreview> {
    let mut bytes = vec![0; OVERLAP + 64 * 1024];
    let mut carry = 0;
    let mut size = 0u64;
    let mut hash = Sha256::new();
    let mut build = None;
    loop {
        let n = reader
            .read(&mut bytes[carry..])
            .map_err(|e| e.to_string())?;
        size += n as u64;
        require(
            size <= MAX_BINARY_SIZE,
            "local build exceeds the 512 MiB limit",
        )?;
        let end = carry + n;
        hash.update(&bytes[carry..end]);
        destination
            .write_all(&bytes[carry..end])
            .map_err(|e| e.to_string())?;
        let scan_end = if n == 0 {
            end
        } else {
            end.saturating_sub(OVERLAP)
        };
        for start in 0..scan_end {
            if !bytes[start..end].starts_with(HEADER) {
                continue;
            }
            let start = start + HEADER.len();
            let limit = end.min(start + MAX_PAYLOAD + FOOTER.len());
            let tail = &bytes[start..limit];
            let Some(footer) = tail
                .windows(FOOTER.len())
                .position(|window| window == FOOTER)
            else {
                continue;
            };
            if let Ok(info) = serde_json::from_slice::<BuildInfo>(&tail[..footer]) {
                require(
                    build.replace(info).is_none(),
                    "multiple embedded Refact build records",
                )?;
            }
        }
        if n == 0 {
            break;
        }
        bytes.copy_within(scan_end..end, 0);
        carry = end - scan_end;
    }
    let build =
        build.ok_or("no embedded Refact build record; rebuild with a supported toolchain")?;
    require(
        build.schema_version == 1
            && version(&build.version)
            && digest(&build.source_sha, 40)
            && native_target(&build.target),
        "invalid embedded Refact build record",
    )?;
    Ok(LocalBuildPreview {
        host_matches: build.target == host,
        build,
        size,
        sha256: hex::encode(hash.finalize()),
        host_target: host.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "x86_64-unknown-linux-gnu";

    fn inspect(reader: impl Read, host: &str) -> ContractResult<LocalBuildPreview> {
        inspect_and_copy(reader, host, std::io::sink())
    }

    fn record(target: &str) -> Vec<u8> {
        let payload = serde_json::to_vec(&BuildInfo {
            schema_version: 1,
            version: "8.9.0-main-298-86d0dde2".into(),
            source_sha: "a".repeat(40),
            target: target.into(),
        })
        .unwrap();
        [HEADER, payload.as_slice(), FOOTER].concat()
    }

    #[test]
    fn identifies_and_hashes_local_build_across_chunk_boundary() {
        let mut bytes = vec![b'x'; 64 * 1024 - 4];
        bytes.extend(record(HOST));
        bytes.extend(b"trailing executable data");
        let info = inspect(bytes.as_slice(), HOST).unwrap();
        assert!(info.host_matches);
        assert_eq!(info.build.version, "8.9.0-main-298-86d0dde2");
        assert_eq!(info.build.source_sha, "a".repeat(40));
        assert_eq!(info.sha256, hex::encode(Sha256::digest(&bytes)));
        assert_eq!(info.size as usize, bytes.len());
    }

    #[test]
    fn distinguishes_foreign_target_and_rejects_ambiguous_records() {
        let foreign = record("aarch64-apple-darwin");
        assert!(!inspect(foreign.as_slice(), HOST).unwrap().host_matches);
        let duplicate = [record(HOST), foreign].concat();
        assert_eq!(
            inspect(duplicate.as_slice(), HOST).unwrap_err(),
            "multiple embedded Refact build records"
        );
        assert!(inspect(b"not a build".as_slice(), HOST).is_err());
    }
}
