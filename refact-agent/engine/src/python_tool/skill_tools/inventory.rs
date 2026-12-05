//! Bind an already-activated skill to a matching engine-owned execution grant.
use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use refact_skills::tool_manifest::{SkillToolDeclaration, SkillToolManifest, MAX_MANIFEST_BYTES};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::SkillToolError as Error;

pub(crate) const MANIFEST_FILE: &str = "tools.json";
const SKILL_FILE: &str = "SKILL.md";
const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_SKILL_BYTES: usize = 100 * 1024;
pub(crate) type Revision = [u8; 32];

/// Trusted integration input, never a wire/model-supplied argument. The engine pins the
/// selected winner (not a shadowed candidate) in its chat and effective checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActiveSkillRevision {
    pub chat_id: String,
    pub checkout: Option<PathBuf>,
    pub skill_id: String,
    pub canonical_root: PathBuf,
    pub skill_sha256: Revision,
}

/// A separate, explicitly authorized record from the host trust store. Do not derive one
/// automatically from discovery, installed status, current on-disk bytes, or skill claims.
#[derive(Clone, Debug)]
pub(crate) struct SkillToolGrant {
    pub active: ActiveSkillRevision,
    pub manifest_sha256: Revision,
    /// Exact set of manifest entrypoint paths, sharing a digest if tools use one file.
    pub entrypoints: BTreeMap<String, Revision>,
}

pub(crate) struct AuthorizedSkillTools {
    pub(super) active: ActiveSkillRevision,
    grant: SkillToolGrant,
    pub(super) valid_until: CancellationToken,
    tools: BTreeMap<String, BoundTool>,
}

pub(super) struct BoundTool {
    pub(super) declaration: SkillToolDeclaration,
    pub(super) source: Arc<str>,
}

impl AuthorizedSkillTools {
    /// `valid_until` is owned by the activation authority. Cancel it when this activation,
    /// trust grant, or scope is revoked. Binding is all-or-nothing; no partial inventory.
    pub(crate) async fn bind(
        active: ActiveSkillRevision,
        grant: SkillToolGrant,
        valid_until: CancellationToken,
    ) -> Result<Self, Error> {
        if active != grant.active
            || active.chat_id.is_empty()
            || !valid_skill_id(&active.skill_id)
            || !active.canonical_root.is_absolute()
            || active.canonical_root.parent().is_none()
        {
            return Err(Error::Unverified);
        }
        let pinned = grant.clone();
        let tools = blocking_verify(pinned, &valid_until).await?;
        if valid_until.is_cancelled() {
            return Err(Error::Stale);
        }
        Ok(Self {
            active,
            grant,
            valid_until,
            tools,
        })
    }

    pub(crate) fn inventory(&self) -> impl Iterator<Item = (&str, &SkillToolDeclaration)> {
        self.tools.iter().filter_map(|(id, tool)| {
            (!self.valid_until.is_cancelled()).then_some((id.as_str(), &tool.declaration))
        })
    }

    pub(super) fn paths(&self) -> Vec<PathBuf> {
        [SKILL_FILE, MANIFEST_FILE]
            .into_iter()
            .chain(self.grant.entrypoints.keys().map(String::as_str))
            .map(|relative| self.active.canonical_root.join(relative))
            .collect()
    }

    pub(super) fn manifest_revision(&self) -> Revision {
        self.grant.manifest_sha256
    }

    pub(super) fn entrypoint_revision(&self, entrypoint: &str) -> Revision {
        // A BoundTool only exists when this exact entrypoint is pinned.
        self.grant.entrypoints[entrypoint]
    }

    pub(super) fn resolve(&self, id: &str) -> Result<&BoundTool, Error> {
        if self.valid_until.is_cancelled() {
            return Err(Error::Stale);
        }
        self.tools.get(id).ok_or(Error::UnknownTool)
    }

    pub(super) async fn check_files(&self) -> Result<(), Error> {
        blocking_verify(self.grant.clone(), &self.valid_until).await?;
        Ok(())
    }
}

pub(super) fn valid_skill_id(id: &str) -> bool {
    // Permit exactly one optional plugin prefix; keep the qualifier disjoint from the
    // manifest's namespace and from the separator used in dispatch IDs.
    let part = |s: &str| s.len() <= 64 && refact_skills::validate_skill_id(s).is_ok();
    id.split_once(':')
        .map_or_else(|| part(id), |(plugin, name)| part(plugin) && part(name))
}

async fn blocking_verify(
    grant: SkillToolGrant,
    cancel: &CancellationToken,
) -> Result<BTreeMap<String, BoundTool>, Error> {
    if cancel.is_cancelled() {
        return Err(Error::Stale);
    }
    let work_cancel = cancel.child_token();
    let _stop_on_drop = work_cancel.clone().drop_guard();
    let work = tokio::task::spawn_blocking(move || verify_files(&grant, &work_cancel));
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::Stale),
        result = work => result.map_err(|_| Error::Unverified)?,
    }
}

fn verify_files(
    grant: &SkillToolGrant,
    cancel: &CancellationToken,
) -> Result<BTreeMap<String, BoundTool>, Error> {
    let same = |bytes: &[u8], expected: Revision| -> Result<(), Error> {
        if cancel.is_cancelled() {
            return Err(Error::Stale);
        }
        if Revision::from(Sha256::digest(bytes)) != expected {
            return Err(Error::Unverified);
        }
        Ok(())
    };
    if !cfg!(unix) {
        return Err(Error::UnsupportedPlatform);
    }
    let root = &grant.active.canonical_root;
    let active = read_file(root, SKILL_FILE, MAX_SKILL_BYTES).map_err(|_| Error::Unverified)?;
    same(&active, grant.active.skill_sha256)?;
    let bytes =
        read_file(root, MANIFEST_FILE, MAX_MANIFEST_BYTES).map_err(|_| Error::ManifestFile)?;
    same(&bytes, grant.manifest_sha256)?;
    let manifest = SkillToolManifest::parse(&bytes).map_err(Error::Manifest)?;
    let mut sources = BTreeMap::<&str, Arc<str>>::new();
    let mut tools = BTreeMap::new();
    for tool in manifest.inventory() {
        if cancel.is_cancelled() {
            return Err(Error::Stale);
        }
        let path = tool.entrypoint.as_str();
        let invalid = || Error::Entrypoint(path.to_owned());
        if !path.ends_with(".py") {
            return Err(invalid());
        }
        let source = if let Some(source) = sources.get(path) {
            source.clone()
        } else {
            let expected = grant.entrypoints.get(path).ok_or(Error::Unverified)?;
            let bytes = read_file(root, path, MAX_SOURCE_BYTES).map_err(|_| invalid())?;
            same(&bytes, *expected)?;
            let source = Arc::<str>::from(String::from_utf8(bytes).map_err(|_| invalid())?);
            sources.insert(path, source.clone());
            source
        };
        let id = format!("{}/{}", grant.active.skill_id, tool.id);
        tools.insert(
            id,
            BoundTool {
                source,
                declaration: tool.clone(),
            },
        );
    }
    if sources.len() != grant.entrypoints.len() {
        return Err(Error::Unverified);
    }
    Ok(tools)
}

fn read_file(root: &Path, relative: &str, max: usize) -> io::Result<Vec<u8>> {
    let file = open_contained(root, Path::new(relative))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

#[cfg(unix)]
fn open_contained(root: &Path, path: &Path) -> io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::fs::{File, OpenOptions};
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    };
    use std::path::Component;

    fn openat(dir: &File, name: &std::ffi::OsStr, flags: libc::c_int) -> io::Result<File> {
        let name = CString::new(name.as_encoded_bytes())?;
        // SAFETY: the directory handle and C string stay live throughout the call;
        // no create flag is used. A successful open gives us sole ownership of the fd.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    let mut dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open("/")?;
    let mut root_parts = root.components();
    if root_parts.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Walk even the root's ancestors without following symlinks. Open and then
    // verify bytes from one file handle; execution never uses a checked pathname.
    for component in root_parts {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        dir = openat(&dir, name, libc::O_DIRECTORY)?;
    }
    let mut parts = path.components().peekable();
    while let Some(component) = parts.next() {
        let Component::Normal(name) = component else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if parts.peek().is_none() {
            return openat(&dir, name, libc::O_NONBLOCK);
        }
        dir = openat(&dir, name, libc::O_DIRECTORY)?;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

// Fail closed rather than substitute check-then-open for handle-relative containment.
#[cfg(not(unix))]
fn open_contained(_: &Path, _: &Path) -> io::Result<std::fs::File> {
    Err(io::ErrorKind::Unsupported.into())
}
