//! Review of immutable resolved skill files. Never execute candidate content or resolve secrets.
use std::path::{Path, PathBuf};

use refact_skills::{
    pack_source::{self, ResolvedPack, SourceTree},
    preflight::{Observation, Observations, Requirements},
    staged_review::{self as review, PreviewExcerpt, ReviewInput, ReviewReport, StagedFile},
};
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct SnapshotReview {
    #[serde(flatten)]
    pub report: ReviewReport,
    pub origin: String,
    pub candidate_id: String,
    pub inline_hooks: Vec<String>,
    pub compatibility_declared: bool,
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
    let instruction = "Enable for this chat only. This adds untrusted instructions. No files are installed, no scripts are run, and no tools or permissions are granted. Host checks are observations, not sandbox guarantees.\n\n";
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

pub(crate) async fn read_baseline(base: &Path, name: &str) -> Result<Option<SourceTree>, String> {
    let skills = base.join("skills");
    let target = skills.join(name);
    for dir in [&skills, &target] {
        match tokio::fs::symlink_metadata(dir).await {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => (),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => return Err("Cannot safely read the installed skill baseline".into()),
        }
    }
    pack_source::installed_tree(base, &format!("skills/{name}"))
        .await
        .map(Some)
        .map_err(|_| "Cannot safely read the installed skill baseline".into())
}

// A person approves a one-shot token plus the full digest. No source I/O is needed at commit.
#[derive(Default)]
pub(crate) struct InstallStages {
    pending: std::sync::Mutex<
        std::collections::HashMap<uuid::Uuid, (std::time::Instant, StagedInstall)>,
    >,
    pub(crate) publish: tokio::sync::Mutex<()>,
}

pub(crate) struct StagedInstall {
    pub pack: ResolvedPack,
    pub digest: String,
    pub scope: String,
    pub base: std::path::PathBuf,
    pub baseline_digest: Option<String>,
    pub item_id: String,
    #[allow(dead_code)] // Reserved for the durable receipt integration (SK-10/SK-16).
    pub source: ResolvedIdentity,
}

/// Transport-resolved evidence; not a durable receipt and not a capability grant.
#[derive(Serialize)]
pub(crate) struct ResolvedIdentity {
    pub locator: pack_source::PackSource,
    pub path_in_source: String,
    pub candidate_id: String,
    pub revision: String,
    pub catalog_id: Option<String>,
    pub provider: Option<refact_skills::catalog::CatalogProvider>,
    pub clawhub_identity: Option<(String, String, String)>,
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

    pub fn take(&self, id: uuid::Uuid, digest: &str) -> Result<StagedInstall, String> {
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "Skill review storage unavailable")?;
        let Some((time, stage)) = pending.get(&id) else {
            return Err("Skill review has expired; review it again".into());
        };
        if time.elapsed() >= std::time::Duration::from_secs(300) || stage.digest != digest {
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

pub(crate) async fn publish_skill(stage: &StagedInstall) -> Result<PathBuf, String> {
    let name = &stage.pack.metadata.name;
    let parent = stage.base.join("skills");
    let prior = read_baseline(&stage.base, name).await?;
    if prior.as_ref().map(baseline_digest).transpose()? != stage.baseline_digest {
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
    if baseline_digest(&written)? != stage.digest {
        return Err("Staged files do not match the approved digest".into());
    }
    let target = canonical.join(name);
    let backup = staging.path().join("previous");
    let existing = stage.baseline_digest.is_some();
    if existing {
        tokio::fs::rename(&target, &backup)
            .await
            .map_err(|_| "Cannot stage the old skill")?;
        let actual = refact_skills::pack_source::installed_tree(staging.path(), "previous")
            .await
            .ok()
            .and_then(|tree| baseline_digest(&tree).ok());
        if actual != stage.baseline_digest {
            return restore_skill(
                staging,
                &backup,
                &target,
                "Installed files changed after review; review the skill again",
            )
            .await;
        }
    } else if !matches!(tokio::fs::symlink_metadata(&target).await, Err(err) if err.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("destination already exists".into());
    }
    if rename_without_replacing(&incoming, &target).await.is_err() {
        if existing {
            return restore_skill(staging, &backup, &target, "Cannot publish the staged skill")
                .await;
        }
        return Err("Cannot publish the staged skill".into());
    }
    Ok(target.join("SKILL.md"))
}

/// Never overwrite an unexpected entry created during an install or rollback on Linux.
async fn rename_without_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // Both C strings stay alive through the call. Never fall back to overwrite on error.
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        match tokio::fs::symlink_metadata(to).await {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tokio::fs::rename(from, to).await
            }
            Err(err) => Err(err),
            Ok(_) => Err(std::io::ErrorKind::AlreadyExists.into()),
        }
    }
}

async fn restore_skill(
    staging: tempfile::TempDir,
    backup: &Path,
    target: &Path,
    error: &str,
) -> Result<PathBuf, String> {
    if rename_without_replacing(backup, target).await.is_err() {
        return Err(format!(
            "Cannot restore the old skill; backup kept in {}",
            staging.keep().display()
        ));
    }
    Err(error.into())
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
        prior: Option<&refact_skills::pack_source::SourceTree>,
    ) -> StagedInstall {
        let review = describe(&pack, "Fixture", prior, true).unwrap();
        assert_eq!(
            review.report.inventory.scripts[0]
                .preview
                .as_ref()
                .unwrap()
                .text,
            "#!/bin/sh\necho review-only\n"
        );
        let source = ResolvedIdentity {
            locator: refact_skills::pack_source::PackSource::Local {
                path: "packs".into(),
            },
            path_in_source: String::new(),
            revision: pack.metadata.revision.clone(),
            candidate_id: pack.metadata.candidate_id.clone(),
            catalog_id: None,
            provider: None,
            clawhub_identity: None,
        };
        StagedInstall {
            pack,
            scope: "global".into(),
            base,
            item_id: "example".into(),
            baseline_digest: prior.map(baseline_digest).transpose().unwrap(),
            digest: review.report.digest,
            source,
        }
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
        assert!(stages.take(token, "sha256:wrong").is_err());
        let other = review_pack("Source changed after review");
        assert_ne!(
            describe(&other, "Fixture", None, true)
                .unwrap()
                .report
                .digest,
            digest
        );
        let staged = stages.take(token, &digest).unwrap();
        assert!(stages.take(token, &digest).is_err());
        let file = publish_skill(&staged).await.unwrap();
        assert!(std::fs::read_to_string(file)
            .unwrap()
            .ends_with("Reviewed body"));
        let tree = read_baseline(&base, "example").await.unwrap().unwrap();
        assert_eq!(baseline_digest(&tree).unwrap(), digest);
    }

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
        let stage = review_stage(base.clone(), review_pack("New"), Some(&baseline));
        let review = describe(&stage.pack, "Fixture", Some(&baseline), false).unwrap();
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
        publish_skill(&review_stage(base, review_pack("New"), Some(&baseline)))
            .await
            .unwrap();
        assert!(!obsolete.exists());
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
