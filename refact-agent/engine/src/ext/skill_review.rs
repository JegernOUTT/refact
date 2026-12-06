//! Review of immutable resolved skill files. Never execute candidate content or resolve secrets.
use std::path::{Path, PathBuf};

use refact_skills::{
    pack_source::{self, ResolvedPack, SourceTree},
    preflight::{Observation, Observations, Requirements},
    install_plan::{ReplacementPlan, StagedSkill, TreeEntry, TreeSnapshot},
    provenance::{
        InstallScope, InstalledSkill, InstalledSkillId, RequestedSelector, ResolvedRevision,
    },
    staged_review::{self as review, PreviewExcerpt, ReviewInput, ReviewReport, StagedFile},
};
use serde::Serialize;

#[derive(Clone, Serialize)]
pub(crate) struct SnapshotReview {
    #[serde(flatten)]
    pub report: ReviewReport,
    pub origin: String,
    pub candidate_id: String,
    pub inline_hooks: Vec<String>,
    pub compatibility_declared: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<ReviewDestination>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_revision: Option<ResolvedRevision>,
}

#[derive(Clone, Serialize)]
pub(crate) struct ReviewDestination {
    pub scope: String,
    pub path: PathBuf,
}

pub(crate) fn describe(
    pack: &ResolvedPack,
    origin: &str,
    baseline: Option<&SourceTree>,
    public_preview: bool,
) -> Result<SnapshotReview, String> {
    let raw = pack
        .files
        .get("SKILL.md")
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .ok_or("Invalid staged SKILL.md")?;
    pack_source::validate_staged_skill(raw, &pack.metadata.name).map_err(|e| e.to_string())?;
    let requirements = pack_source::staged_requirements(raw)?;
    let inline_hooks = pack_source::staged_inline_hooks(raw)?;
    // Enforce the declaration limits before probing the host.
    let files = descriptors(pack, public_preview);
    let baseline = baseline.map(tree_descriptors);
    let build = |observations: &Observations| {
        review::build_report(ReviewInput {
            name: &pack.metadata.name,
            provenance: review::Provenance {
                source: "Resolved skill source",
                revision: Some(&pack.metadata.revision),
            },
            files: &files,
            installed: baseline.as_deref(),
            requirements: &requirements,
            observations,
            // No current adapter supplies an audit assertion tied to these exact bytes.
            audit: None,
        })
        .map_err(|e| e.to_string())
    };
    build(&Observations::default())?;
    Ok(SnapshotReview {
        report: build(&observe(
            &requirements,
            std::env::consts::OS,
            std::env::var_os("PATH").as_deref(),
            |name| std::env::var_os(name).is_some(),
        ))?,
        origin: origin
            .chars()
            .filter(|c| {
                !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
            .take(2048)
            .collect(),
        candidate_id: pack.metadata.candidate_id.clone(),
        inline_hooks,
        compatibility_declared: requirements.compatibility.is_some(),
        invocation: None,
        destination: None,
        installed_revision: None,
    })
}

pub(crate) fn descriptors(pack: &ResolvedPack, public_preview: bool) -> Vec<StagedFile<'_>> {
    // Keep the entire approval payload small even if the skill has many scripts.
    let mut remaining = 4096;
    let manifest = pack
        .files
        .get(review::TOOL_MANIFEST_PATH)
        .and_then(|bytes| refact_skills::tool_manifest::SkillToolManifest::parse(bytes).ok());
    pack.files
        .iter()
        .map(|(path, bytes)| {
            let executable = pack.executable.contains(path);
            // Don't disclose workspace/local configuration, personalized content, or host values.
            // For a public download show text, not rendered markdown, links, or terminal escapes.
            let preview = (public_preview
                && remaining > 0
                && (review::might_be_executable(path, bytes, executable)
                    || manifest.as_ref().is_some_and(|manifest| {
                        manifest
                            .inventory()
                            .iter()
                            .any(|tool| &tool.entrypoint == path)
                    })))
            .then(|| std::str::from_utf8(bytes).ok())
            .flatten()
            .and_then(|text| {
                let end = text.floor_char_boundary(remaining.min(1024));
                let excerpt = &text[..end];
                if excerpt.chars().any(|c| {
                    c.is_control() && !matches!(c, '\n' | '\r' | '\t')
                        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                }) {
                    return None;
                }
                remaining -= end;
                Some(PreviewExcerpt {
                    text: excerpt,
                    truncated: end < text.len(),
                })
            });
            StagedFile {
                path,
                bytes,
                executable,
                preview,
            }
        })
        .collect()
}

pub(super) fn installed_snapshot(tree: &SourceTree) -> Result<TreeSnapshot, String> {
    TreeSnapshot::from_entries(
        tree.installed_dirs()
            .map(|path| TreeEntry::Directory {
                path,
            })
            .chain(tree.paths().map(|path| TreeEntry::File {
                path,
                bytes: tree.file(path).expect("path belongs to tree"),
                executable: tree.is_executable(path),
            })),
    )
    .map_err(|e| e.to_string())
}

pub(super) fn pack_snapshot(pack: &ResolvedPack) -> Result<TreeSnapshot, String> {
    for path in pack.files.keys() {
        validate_payload_path(path)?;
    }
    TreeSnapshot::from_entries(pack.files.iter().map(|(path, bytes)| TreeEntry::File {
        path,
        bytes,
        executable: pack.executable.contains(path),
    }))
    .map_err(|e| e.to_string())
}

pub(crate) fn tree_descriptors(tree: &SourceTree) -> Vec<StagedFile<'_>> {
    tree.paths()
        .map(|path| StagedFile {
            path,
            bytes: tree.file(path).expect("path belongs to tree"),
            executable: tree.is_executable(path),
            preview: None,
        })
        .collect()
}

pub(crate) fn activation_preview(snapshot: &SnapshotReview) -> Result<String, String> {
    let instruction = "Enable for this chat only. This adds untrusted instructions. No files are installed and no tools or permissions are granted. The reviewed invocation settings can apply on a normal chat turn. Host checks are observations, not sandbox guarantees.\n\n";
    approval_preview(snapshot, instruction)
}

pub(crate) fn update_preview(snapshot: &SnapshotReview) -> Result<String, String> {
    approval_preview(snapshot, "Replace the entire installed skill with the exact staged upstream revision. Local edits and paths absent upstream are removed. This does not activate the skill, run scripts or hooks, or authorize tools.\n\n")
}

pub(crate) fn install_preview(snapshot: &SnapshotReview) -> Result<String, String> {
    approval_preview(snapshot, "Install these exact files at the reviewed destination. This does not activate the skill, run scripts or hooks, or authorize runtime tools. A replacement removes obsolete files.\n\n")
}

fn approval_preview(snapshot: &SnapshotReview, instruction: &str) -> Result<String, String> {
    let mut text = instruction.to_owned();
    text.push_str(
        &serde_json::to_string_pretty(snapshot).map_err(|_| "Cannot display skill review")?,
    );
    // The normal approval broker caps its command text. Never request approval of a partial review.
    if text.len() > 16_000 {
        return Err("Skill review exceeds the chat approval display limit".into());
    }
    Ok(text)
}

pub(super) fn observe(
    req: &Requirements,
    os: &str,
    path: Option<&std::ffi::OsStr>,
    env_present: impl Fn(&str) -> bool,
) -> Observations {
    use Observation::{Absent, Present, Unknown};
    let platforms = req
        .platforms
        .iter()
        .map(|name| {
            let canonical = match name.as_str() {
                "darwin" | "macos" => "macos",
                "win32" | "windows" => "windows",
                "linux" => "linux",
                "freebsd" => "freebsd",
                "openbsd" => "openbsd",
                "android" => "android",
                _ => return (name.clone(), Unknown),
            };
            (name.clone(), if canonical == os { Present } else { Absent })
        })
        .collect();
    let binaries = req
        .all_binaries
        .iter()
        .chain(&req.any_binaries)
        .map(|name| (name.clone(), binary_on_path(path, name)))
        .collect();
    let environment = req
        .environment
        .iter()
        .map(|name| {
            (
                name.clone(),
                if env_present(name.as_str()) {
                    Present
                } else {
                    Absent
                },
            )
        })
        .collect();
    // A PATH filename doesn't verify a runtime, version, or sandbox availability.
    Observations {
        platforms,
        binaries,
        environment,
        ..Default::default()
    }
}

fn binary_on_path(path: Option<&std::ffi::OsStr>, name: &str) -> Observation {
    use Observation::{Absent, Present, Unknown};
    if !cfg!(unix)
        || name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    {
        return Unknown;
    }
    let Some(path) = path else {
        return Unknown;
    };
    let mut unknown = false;
    for (index, dir) in std::env::split_paths(path).enumerate() {
        if index >= 64 {
            return Unknown;
        }
        if !dir.is_absolute() {
            unknown = true; // Don't interpret relative entries against an unrelated cwd.
            continue;
        }
        match std::fs::metadata(dir.join(name)) {
            Ok(meta) if meta.is_file() => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o111 != 0 {
                        return Present;
                    }
                }
            }
            Ok(_) => (),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => unknown = true,
        }
    }
    if unknown {
        Unknown
    } else {
        Absent
    }
}

pub(crate) struct InstalledBaseline {
    pub tree: SourceTree,
    pub receipt: Option<InstalledSkill>,
    receipt_bytes: Option<Vec<u8>>,
}

pub(crate) async fn read_baseline(
    base: &Path,
    name: &str,
) -> Result<Option<InstalledBaseline>, String> {
    pack_source::check_path(name, false).map_err(|e| e.to_string())?;
    if name.contains('/') {
        return Err("Invalid install name".into());
    }
    let skills = base.join("skills");
    let target = skills.join(name);
    for dir in [&skills, &target] {
        match tokio::fs::symlink_metadata(dir).await {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => (),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => return Err("Cannot safely read the installed skill baseline".into()),
        }
    }
    read_snapshot(base, &format!("skills/{name}"))
        .await
        .map(Some)
}

async fn read_snapshot(base: &Path, relative: &str) -> Result<InstalledBaseline, String> {
    let tree = pack_source::installed_tree(base, relative)
        .await
        .map_err(|e| e.to_string())?;
    let receipt_bytes = pack_source::installed_receipt_bytes(base, relative)
        .await
        .map_err(|e| e.to_string())?;
    let receipt = receipt_bytes
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|_| "Invalid managed skill receipt")?;
    Ok(InstalledBaseline {
        tree,
        receipt,
        receipt_bytes,
    })
}

// A person approves a one-shot token plus the full digest. No source I/O is needed at commit.
#[derive(Default)]
pub(crate) struct InstallStages {
    pending: std::sync::Mutex<
        std::collections::HashMap<uuid::Uuid, (std::time::Instant, StagedInstall)>,
    >,
    pub(crate) publish: tokio::sync::Mutex<()>,
    // Projection must not race a tracked swap. Separate from publish: temporary Save
    // holds its chat session while publishing, so never lock sessions under publish.
    pub(crate) activation_boundary: tokio::sync::Mutex<()>,
}

pub(crate) struct StagedInstall {
    pub pack: ResolvedPack,
    pub digest: String,
    pub scope: String,
    pub base: std::path::PathBuf,
    baseline: Option<(refact_skills::provenance::Sha256Digest, Option<Vec<u8>>)>,
    pub(super) upstream_update: bool,
    pub item_id: String,
    receipt: InstalledSkill,
}

impl StagedInstall {
    pub(crate) fn new(
        pack: ResolvedPack,
        review: &SnapshotReview,
        base: PathBuf,
        prior: Option<InstalledBaseline>,
        item_id: String,
        (selector, exact): (RequestedSelector, ResolvedRevision),
    ) -> Result<Self, String> {
        let destination = review
            .destination
            .as_ref()
            .ok_or("Missing review destination")?;
        let scope = match destination.scope.as_str() {
            "local" => InstallScope::Local,
            "global" => InstallScope::Global,
            _ => return Err("Invalid skill scope".into()),
        };
        let id = InstalledSkillId::new(scope, &pack.metadata.name).map_err(|e| e.to_string())?;
        if destination.path != base.join("skills").join(id.name()) {
            return Err("Skill review destination does not match staging".into());
        }
        let validated =
            StagedSkill::new(selector, exact, pack_snapshot(&pack)?).map_err(|e| e.to_string())?;
        let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let receipt = match prior.as_ref().and_then(|old| old.receipt.as_ref()) {
            Some(old) if *old.id() != id => {
                return Err("Installed skill receipt has the wrong target identity".into())
            }
            Some(old)
                if old.tree_digest() == validated.tree().digest()
                    && old.requested() == validated.requested()
                    && old.resolved() == validated.resolved() =>
            {
                old.clone()
            }
            Some(old) => validated.replacement_record(old, now),
            None => validated.initial_record(id, now),
        };
        Self::with_receipt(pack, review, base, prior, item_id, receipt, false)
    }

    pub(super) fn for_update(
        pack: ResolvedPack,
        review: &SnapshotReview,
        base: PathBuf,
        prior: InstalledBaseline,
        plan: ReplacementPlan,
    ) -> Result<Self, String> {
        if installed_snapshot(&prior.tree)?.digest() != plan.expected_local_digest
            || pack_snapshot(&pack)?.digest() != plan.next_record.tree_digest()
        {
            return Err("Update stage does not match the replacement plan".into());
        }
        let item_id = plan.next_record.id().name().to_owned();
        Self::with_receipt(
            pack,
            review,
            base,
            Some(prior),
            item_id,
            plan.next_record,
            true,
        )
    }

    fn with_receipt(
        pack: ResolvedPack,
        review: &SnapshotReview,
        base: PathBuf,
        prior: Option<InstalledBaseline>,
        item_id: String,
        receipt: InstalledSkill,
        upstream_update: bool,
    ) -> Result<Self, String> {
        if review::snapshot_digest(&descriptors(&pack, false)).map_err(|e| e.to_string())?
            != review.report.digest
        {
            return Err("Staged files do not match the review digest".into());
        }
        let scope = match receipt.id().scope() {
            InstallScope::Global => "global",
            InstallScope::Local => "local",
        };
        if receipt.id().name() != pack.metadata.name
            || !review.destination.as_ref().is_some_and(|dest| {
                dest.scope == scope && dest.path == base.join("skills").join(receipt.id().name())
            })
        {
            return Err("Skill review destination does not match staging".into());
        }
        let baseline = prior
            .map(|old| {
                Ok::<_, String>((installed_snapshot(&old.tree)?.digest(), old.receipt_bytes))
            })
            .transpose()?;
        Ok(Self {
            pack,
            digest: review.report.digest.clone(),
            scope: scope.into(),
            base,
            baseline,
            upstream_update,
            item_id,
            receipt,
        })
    }

    fn matches_baseline(&self, old: Option<&InstalledBaseline>) -> Result<bool, String> {
        match (&self.baseline, old) {
            (None, None) => Ok(true),
            (Some((digest, raw)), Some(old)) => {
                Ok(*digest == installed_snapshot(&old.tree)?.digest() && *raw == old.receipt_bytes)
            }
            _ => Ok(false),
        }
    }
}

impl InstallStages {
    pub fn put(&self, stage: StagedInstall) -> Result<uuid::Uuid, String> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "Skill review storage unavailable")?;
        pending.retain(|_, (time, _)| time.elapsed() < std::time::Duration::from_secs(300));
        if pending.len() >= 4 {
            if let Some(oldest) = pending
                .iter()
                .min_by_key(|(_, (time, _))| *time)
                .map(|(key, _)| *key)
            {
                pending.remove(&oldest);
            }
        }
        let id = uuid::Uuid::new_v4();
        pending.insert(id, (std::time::Instant::now(), stage));
        Ok(id)
    }

    pub fn take(
        &self,
        id: uuid::Uuid,
        digest: &str,
        upstream_update: bool,
    ) -> Result<StagedInstall, String> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "Skill review storage unavailable")?;
        let Some((time, stage)) = pending.get(&id) else {
            return Err("Skill review has expired; review it again".into());
        };
        if time.elapsed() >= std::time::Duration::from_secs(300)
            || stage.digest != digest
            || stage.upstream_update != upstream_update
        {
            return Err("Approval does not match the staged skill; review it again".into());
        }
        Ok(pending
            .remove(&id)
            .expect("stage exists under the same lock")
            .1)
    }
}

pub(crate) fn baseline_digest(tree: &SourceTree) -> Result<String, String> {
    review::snapshot_digest(&tree_descriptors(tree)).map_err(|e| e.to_string())
}

pub(super) fn validate_payload_path(path: &str) -> Result<(), String> {
    pack_source::check_path(path, false).map_err(|e| e.to_string())?;
    if path
        .split('/')
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case(pack_source::INSTALL_RECEIPT_FILE))
    {
        return Err("Pack contains a reserved install receipt path".into());
    }
    Ok(())
}

pub(crate) async fn publish_skill(stage: &StagedInstall) -> Result<PathBuf, String> {
    publish_with_check(stage, || {}).await
}

async fn publish_with_check(
    stage: &StagedInstall,
    before_rename: impl FnOnce(),
) -> Result<PathBuf, String> {
    let name = &stage.pack.metadata.name;
    let parent = stage.base.join("skills");
    let prior = read_baseline(&stage.base, name).await?;
    if let Some(old) = prior.as_ref().filter(|_| !stage.upstream_update) {
        if old.receipt.as_ref().is_some_and(|receipt| {
            receipt.id() == stage.receipt.id()
                && receipt.requested() == stage.receipt.requested()
                && receipt.resolved() == stage.receipt.resolved()
                && receipt.tree_digest() == stage.receipt.tree_digest()
        }) && installed_snapshot(&old.tree)?.digest() == stage.receipt.tree_digest()
        {
            return Ok(parent.join(name).join("SKILL.md"));
        }
    }
    if !stage.matches_baseline(prior.as_ref())? {
        return Err("Installed files changed after review; review the skill again".into());
    }
    tokio::fs::create_dir_all(&parent)
        .await
        .map_err(|_| "Cannot create skill destination")?;
    let base = dunce::canonicalize(&stage.base).map_err(|_| "Invalid install scope")?;
    if base != stage.base {
        return Err("Skill destination no longer matches the reviewed scope".into());
    }
    let canonical = dunce::canonicalize(&parent).map_err(|_| "Invalid skill destination")?;
    if canonical != base.join("skills") {
        return Err("Skill destination escapes its scope".into());
    }
    let staging = tempfile::tempdir_in(&canonical).map_err(|_| "Cannot stage skill")?;
    let incoming = staging.path().join("incoming");
    tokio::fs::create_dir(&incoming)
        .await
        .map_err(|_| "Cannot stage skill")?;
    for (label, bytes) in &stage.pack.files {
        validate_payload_path(label)?;
        let path = incoming.join(label);
        tokio::fs::create_dir_all(path.parent().ok_or("Invalid staged path")?)
            .await
            .map_err(|_| "Cannot stage skill directory")?;
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|_| "Cannot stage skill file")?;
        #[cfg(unix)]
        if stage.pack.executable.contains(label) {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .await
                .map_err(|_| "Cannot stage executable permissions")?;
        }
    }
    let written = pack_source::installed_tree(staging.path(), "incoming")
        .await
        .map_err(|_| "Cannot verify staged files")?;
    if installed_snapshot(&written)?.digest() != stage.receipt.tree_digest()
        || baseline_digest(&written)? != stage.digest
    {
        return Err("Staged files do not match the approved digest".into());
    }
    let mut receipt = stage.receipt.clone();
    let prior_receipt = prior.as_ref().and_then(|old| old.receipt.as_ref());
    if stage.upstream_update || prior_receipt != Some(&receipt) {
        receipt.record_materialized_at(
            chrono::Utc::now().timestamp_millis().max(0) as u64,
            prior_receipt.is_none(),
        );
    }
    let receipt =
        serde_json::to_vec_pretty(&receipt).map_err(|_| "Cannot serialize skill receipt")?;
    if receipt.len() > 16_384 {
        return Err("Skill receipt is too large".into());
    }
    tokio::fs::write(incoming.join(pack_source::INSTALL_RECEIPT_FILE), receipt)
        .await
        .map_err(|_| "Cannot stage skill receipt")?;
    let target = canonical.join(name);
    let publication = PublishPaths::open(staging.path(), &canonical, name)
        .map_err(|_| "Cannot safely open skill publication directories")?;
    if !stage.matches_baseline(read_baseline(&stage.base, name).await?.as_ref())? {
        return Err("Installed files changed after review; review the skill again".into());
    }
    before_rename();
    if stage.baseline.is_some() {
        // Exchange atomically rather than leave an interval with no skill or receipt.
        publication
            .rename(true)
            .map_err(|_| "Cannot exchange the staged skill atomically")?;
        let old = read_snapshot(staging.path(), "incoming").await;
        if !old
            .as_ref()
            .is_ok_and(|old| stage.matches_baseline(Some(old)).unwrap_or(false))
        {
            if publication.restore().is_err() {
                return Err(format!(
                    "Cannot restore the old skill; backup kept in {}",
                    staging.keep().display()
                ));
            }
            return Err("Installed files changed after review; review the skill again".into());
        }
    } else {
        publication
            .rename(false)
            .map_err(|_| "Cannot publish the staged skill; destination may already exist")?;
    }
    Ok(target.join("SKILL.md"))
}

/// Hold the source and target parent directories across exchange and rollback.
/// A concurrently swapped ancestor cannot redirect an atomic rename outside its scope.
struct PublishPaths {
    source_parent: PathBuf,
    target_parent: PathBuf,
    name: String,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    source_fd: std::os::fd::OwnedFd,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    target_fd: std::os::fd::OwnedFd,
}

impl PublishPaths {
    fn open(source: &Path, target: &Path, name: &str) -> std::io::Result<Self> {
        Ok(Self {
            source_parent: source.to_owned(),
            target_parent: target.to_owned(),
            name: name.to_owned(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            source_fd: open_publish_dir(source)?,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            target_fd: open_publish_dir(target)?,
        })
    }

    fn rename(&self, exchange: bool) -> std::io::Result<()> {
        self.rename_with_check(exchange, true)
    }

    fn restore(&self) -> std::io::Result<()> {
        self.rename_with_check(true, false)
    }

    fn rename_with_check(&self, exchange: bool, _check_paths: bool) -> std::io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            // Preserve the original handles for recovery even if names change during exchange.
            if _check_paths {
                let source = open_publish_dir(&self.source_parent)?;
                let target = open_publish_dir(&self.target_parent)?;
                let same = |a: &std::os::fd::OwnedFd, b| -> std::io::Result<bool> {
                    let a = std::fs::File::from(a.try_clone()?).metadata()?;
                    let b = std::fs::File::from(b).metadata()?;
                    Ok(a.dev() == b.dev() && a.ino() == b.ino())
                };
                if !same(&self.source_fd, source)? || !same(&self.target_fd, target)? {
                    return Err(std::io::ErrorKind::NotFound.into());
                }
            }
            let name = std::ffi::CString::new(self.name.as_bytes())?;
            #[cfg(target_os = "linux")]
            let result = unsafe {
                libc::renameat2(
                    self.source_fd.as_raw_fd(),
                    c"incoming".as_ptr(),
                    self.target_fd.as_raw_fd(),
                    name.as_ptr(),
                    if exchange {
                        libc::RENAME_EXCHANGE
                    } else {
                        libc::RENAME_NOREPLACE
                    },
                )
            };
            #[cfg(target_os = "macos")]
            let result = unsafe {
                libc::renameatx_np(
                    self.source_fd.as_raw_fd(),
                    c"incoming".as_ptr(),
                    self.target_fd.as_raw_fd(),
                    name.as_ptr(),
                    if exchange {
                        libc::RENAME_SWAP
                    } else {
                        libc::RENAME_EXCL
                    },
                )
            };
            if result != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn MoveFileW(src: *const u16, dst: *const u16) -> i32;
            }
            if exchange {
                return Err(std::io::ErrorKind::Unsupported.into());
            }
            let from: Vec<_> = self
                .source_parent
                .join("incoming")
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect();
            let to: Vec<_> = self
                .target_parent
                .join(&self.name)
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect();
            if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = exchange;
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_publish_dir(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let own = |fd| -> std::io::Result<OwnedFd> {
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    };
    let mut dir = own(unsafe { libc::open(c"/".as_ptr(), flags) })?;
    for component in path.components() {
        match component {
            std::path::Component::RootDir => (),
            std::path::Component::Normal(name) => {
                let name = std::ffi::CString::new(name.as_bytes())?;
                dir = own(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) })?;
            }
            _ => return Err(std::io::ErrorKind::InvalidInput.into()),
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review_pack(body: &str) -> refact_skills::pack_source::ResolvedPack {
        use refact_skills::pack_source::{resolve_tree, select, SourceTree};
        let mut tree = SourceTree::default();
        tree.insert(
            "SKILL.md".into(),
            format!("---\nname: example\ndescription: Fixture\n---\n{body}").into_bytes(),
        )
        .unwrap();
        tree.insert_regular(
            "scripts/check.sh".into(),
            b"#!/bin/sh\necho review-only\n".to_vec(),
            cfg!(unix),
        )
        .unwrap();
        select(
            resolve_tree(tree, "test-origin", Some("revision")).unwrap(),
            None,
        )
        .unwrap()
    }

    fn review_stage(
        base: PathBuf,
        pack: refact_skills::pack_source::ResolvedPack,
        prior: Option<InstalledBaseline>,
    ) -> StagedInstall {
        let mut review =
            describe(&pack, "Fixture", prior.as_ref().map(|old| &old.tree), true).unwrap();
        assert_eq!(
            review.report.inventory.scripts[0]
                .preview
                .as_ref()
                .unwrap()
                .text,
            "#!/bin/sh\necho review-only\n"
        );
        review.destination = Some(ReviewDestination {
            scope: "global".into(),
            path: base.join("skills/example"),
        });
        StagedInstall::new(
            pack,
            &review,
            base.clone(),
            prior,
            "example".into(),
            (
                RequestedSelector::Workspace {
                    root: base.display().to_string(),
                    path: "packs".into(),
                },
                ResolvedRevision::Snapshot {
                    source_digest: refact_skills::provenance::Sha256Digest::from_bytes([3; 32]),
                },
            ),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn skill_review_commits_only_the_approved_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(root.path()).unwrap().join("config");
        let stage = review_stage(base.clone(), review_pack("Reviewed body"), None);
        assert!(!base.exists()); // Review did not create any destination.
        let digest = stage.digest.clone();
        let stages = InstallStages::default();
        let token = stages.put(stage).unwrap();
        assert!(stages.take(token, "sha256:wrong", false).is_err());
        let other = review_pack("Source changed after review");
        assert_ne!(
            describe(&other, "Fixture", None, true)
                .unwrap()
                .report
                .digest,
            digest
        );
        let staged = stages.take(token, &digest, false).unwrap();
        assert!(stages.take(token, &digest, false).is_err());
        let file = publish_skill(&staged).await.unwrap();
        assert!(std::fs::read_to_string(file)
            .unwrap()
            .ends_with("Reviewed body"));
        let tree = read_baseline(&base, "example").await.unwrap().unwrap();
        assert_eq!(baseline_digest(&tree.tree).unwrap(), digest);
        let receipt = tree.receipt.unwrap();
        assert_eq!(receipt.id().name(), "example");
        assert_eq!(receipt.id().scope(), InstallScope::Global);
        assert_eq!(receipt.tree_digest(), staged.receipt.tree_digest());
        assert_eq!(receipt.requested(), staged.receipt.requested());
        assert!(receipt.installed_at_ms() >= staged.receipt.installed_at_ms());
        assert_eq!(
            publish_skill(&staged).await.unwrap(),
            base.join("skills/example/SKILL.md")
        );
    }

    #[tokio::test]
    async fn skill_first_install_never_overwrites_a_destination_created_after_review() {
        let root = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(root.path()).unwrap();
        let stage = review_stage(base.clone(), review_pack("Reviewed"), None);
        let target = base.join("skills/example");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("SKILL.md"), "concurrent install").unwrap();
        assert!(publish_skill(&stage).await.is_err());
        assert_eq!(
            std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "concurrent install"
        );
        assert!(!target.join(pack_source::INSTALL_RECEIPT_FILE).exists());
        assert!(!target.join("scripts").exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn skill_update_review_rejects_an_edited_baseline_and_lists_removals() {
        let root = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(root.path()).unwrap();
        let old = publish_skill(&review_stage(base.clone(), review_pack("Old"), None))
            .await
            .unwrap();
        let obsolete = old.with_file_name("obsolete.md");
        std::fs::write(&obsolete, "preserve until approved").unwrap();
        let baseline = read_baseline(&base, "example").await.unwrap().unwrap();
        let old_install_time = baseline.receipt.as_ref().unwrap().installed_at_ms();
        let new = review_pack("New");
        let review = describe(&new, "Fixture", Some(&baseline.tree), false).unwrap();
        let stage = review_stage(base.clone(), new, Some(baseline));
        assert!(
            matches!(review.report.change, refact_skills::staged_review::ReviewChange::Update { destructive: true, changed_files, removed_files, .. } if changed_files == ["SKILL.md"] && removed_files == ["obsolete.md"])
        );
        std::fs::write(&obsolete, "changed after approval request").unwrap();
        assert!(publish_skill(&stage)
            .await
            .unwrap_err()
            .contains("changed after review"));
        assert_eq!(
            std::fs::read_to_string(&obsolete).unwrap(),
            "changed after approval request"
        );
        let baseline = read_baseline(&base, "example").await.unwrap().unwrap();
        publish_skill(&review_stage(
            base.clone(),
            review_pack("New"),
            Some(baseline),
        ))
        .await
        .unwrap();
        assert!(!obsolete.exists());
        let current = read_baseline(&base, "example").await.unwrap().unwrap();
        assert_eq!(current.receipt.unwrap().installed_at_ms(), old_install_time);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn skill_update_rolls_back_a_race_after_the_final_baseline_read() {
        let root = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(root.path()).unwrap();
        let target = publish_skill(&review_stage(base.clone(), review_pack("Old"), None))
            .await
            .unwrap();
        let receipt_path = target.with_file_name(pack_source::INSTALL_RECEIPT_FILE);
        let receipt = std::fs::read(&receipt_path).unwrap();
        let prior = read_baseline(&base, "example").await.unwrap().unwrap();
        let stage = review_stage(base.clone(), review_pack("Incoming"), Some(prior));
        let error = publish_with_check(&stage, || {
            std::fs::write(&target, "Last moment edit").unwrap()
        })
        .await
        .unwrap_err();
        assert!(error.contains("changed after review"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "Last moment edit"
        );
        assert_eq!(std::fs::read(receipt_path).unwrap(), receipt);
        assert_eq!(std::fs::read_dir(base.join("skills")).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn prerequisite_checks_distinguish_missing_unknown_and_never_execute() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let program = dir.path().join("review-fixture");
        std::fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let requirements = Requirements {
            platforms: vec!["darwin".into(), "future-os".into()],
            all_binaries: vec!["review-fixture".into(), "missing".into()],
            runtimes: vec!["python".into()],
            environment: vec![refact_skills::preflight::EnvName::new("EXAMPLE_TOKEN").unwrap()],
            ..Default::default()
        };
        let report = refact_skills::preflight::evaluate(
            &requirements,
            &observe(
                &requirements,
                "linux",
                Some(dir.path().as_os_str()),
                |name| name == "EXAMPLE_TOKEN",
            ),
        );
        use refact_skills::preflight::Status::*;
        assert_eq!(
            report.checks.iter().map(|c| c.status).collect::<Vec<_>>(),
            [Unknown, Met, Missing, Unknown, Met]
        );
        assert_eq!(binary_on_path(None, "missing"), Observation::Unknown);
        assert_eq!(
            binary_on_path(Some(std::ffi::OsStr::new("relative")), "missing"),
            Observation::Unknown
        );
        assert!(!marker.exists());
        assert!(serde_json::to_string(&report)
            .unwrap()
            .contains("EXAMPLE_TOKEN"));
    }
}
