use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use serde_json::{json, Value};
use sha2::Digest;
use refact_python_kernel::protocol::WriteOriginal;
use crate::{
    call_validation::{ChatMessage, DiffChunk},
    privacy::records,
};

pub fn merge_taint(message: &mut ChatMessage, values: &[Value]) -> Result<(), String> {
    for value in values {
        for key in ["privacy_observation", "privacy_shell"] {
            if let Some(observation) = value.get(key) {
                fn rank(v: &Value) -> u8 {
                    match v["status"].as_str() {
                        Some("unavailable") => 4,
                        Some("incomplete") => 3,
                        Some("pending") => 2,
                        _ => u8::from(v["degraded"] == true || v["incomplete"] == true),
                    }
                }
                if message
                    .extra
                    .get(key)
                    .is_none_or(|old| rank(old) <= rank(observation))
                {
                    message.extra.insert(key.into(), observation.clone());
                }
            }
        }
        if value.get("files").is_some() {
            let privacy: refact_privacy::PrivacyRecord =
                serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
            records::merge_records(message, privacy.files);
        }
    }
    Ok(())
}

/// Labels every spelling of each recorded path (its canonical path and registered aliases), so
/// a fresh session finds an artifact's label however a script names the file.
pub async fn restore_ledger(
    workspace: &Path,
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    zones: &records::DerivedPrivacyZones,
) -> Result<(), String> {
    let entries = read_ledger(workspace).await?.unwrap_or_default();
    let mappings =
        crate::files_correction::registered_worktree_path_mappings(gcx.cache_dir.as_path());
    let mut spellings = Vec::with_capacity(entries.len());
    for (path, zone) in entries {
        for spelling in records::record_path_candidates(gcx, &path, &mappings) {
            spellings.push((spelling, zone.clone()));
        }
    }
    records::merge_derived_zones(gcx, zones, spellings)
}

const LEDGER: &str = "privacy_ledger.json";
const RECOVERY_LEDGERS: [&str; 2] = ["privacy_ledger_recovery.json", "privacy_ledger_recovery_alt.json"];
const LEDGER_DIGEST: &str = "privacy_ledger_digest";
type Ledger = Vec<(PathBuf, records::DerivedZone)>;

#[derive(serde::Serialize, serde::Deserialize)]
struct LedgerRecovery {
    signature: String,
    entries: Ledger,
}

fn parse_ledger(bytes: &[u8]) -> Result<Ledger, String> {
    let entries: Ledger = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if entries.len() > 10000 {
        return Err("Python privacy ledger exceeds 10000 entries".into());
    }
    Ok(entries)
}

async fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    use tokio::io::AsyncReadExt;

    let is_regular = |meta: &std::fs::Metadata| meta.is_file() && !is_reparse_point(meta);
    let not_regular = || "Python privacy ledger is not a regular file".to_string();
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if is_regular(&metadata) => (),
        Ok(_) => return Err(not_regular()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(0x0020_0000);
    let mut file = options.open(path).await.map_err(|error| error.to_string())?;
    if !is_regular(&file.metadata().await.map_err(|error| error.to_string())?) {
        return Err(not_regular());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .await
        .map_err(|error| error.to_string())?;
    Ok(Some(bytes))
}

fn ledger_digest(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

async fn ledger_identity(workspace: &Path) -> Result<Vec<u8>, String> {
    let canonical = tokio::fs::canonicalize(workspace).await.map_err(|error| error.to_string())?;
    serde_json::to_vec(&canonical).map_err(|error| error.to_string())
}

async fn current_ledger(workspace: &Path) -> Result<Option<(usize, String)>, String> {
    let Some(marker) = read_optional(&workspace.join(LEDGER_DIGEST)).await? else {
        return Ok(None);
    };
    let marker = std::str::from_utf8(&marker).map_err(|error| error.to_string())?;
    let (slot, digest) = marker.split_once(':').ok_or("Invalid Python privacy ledger marker")?;
    let slot = match slot {
        "0" => 0,
        "1" => 1,
        _ => return Err("Invalid Python privacy recovery slot".into()),
    };
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid Python privacy ledger digest".into());
    }
    Ok(Some((slot, digest.into())))
}

pub(crate) async fn read_ledger(workspace: &Path) -> Result<Option<Ledger>, String> {
    let _guard = ledger_lock().lock().await;
    read_ledger_locked(workspace).await
}

async fn read_ledger_locked(workspace: &Path) -> Result<Option<Ledger>, String> {
    let primary = read_optional(&workspace.join(LEDGER)).await?;
    let consistent = match current_ledger(workspace).await? {
        Some((_, digest)) => primary.as_deref().is_some_and(|bytes| ledger_digest(bytes) == digest),
        None => {
            let mut legacy = true;
            for name in RECOVERY_LEDGERS {
                match tokio::fs::symlink_metadata(workspace.join(name)).await {
                    Ok(_) => legacy = false,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error.to_string()),
                }
            }
            legacy
        }
    };
    if !consistent {
        return Err("Python privacy ledger does not match its recorded digest; run recover_workspace".into());
    }
    primary.as_deref().map(parse_ledger).transpose()
}

pub(crate) async fn repair_ledger(workspace: &Path, key_path: &Path) -> Result<(), String> {
    let _guard = ledger_lock().lock().await;
    if read_ledger_locked(workspace).await.is_ok() {
        return Ok(());
    }
    let _backing = lock_ledger_backing(workspace).await?;
    let reason = match read_ledger_locked(workspace).await {
        Ok(_) => return Ok(()),
        Err(reason) => reason,
    };
    let unavailable = || format!("No verified current Python privacy recovery copy; ledger unchanged: {reason}");
    let (slot, digest) = current_ledger(workspace).await?.ok_or_else(unavailable)?;
    let record = read_optional(&workspace.join(RECOVERY_LEDGERS[slot])).await?.ok_or_else(unavailable)?;
    let record: LedgerRecovery = serde_json::from_slice(&record).map_err(|error| error.to_string())?;
    let copy = serde_json::to_vec(&record.entries).map_err(|error| error.to_string())?;
    let expected = ledger_digest(&copy);
    if expected != digest {
        return Err("Python privacy recovery copy is not the current generation; ledger unchanged".into());
    }
    parse_ledger(&copy)?;
    let key = super::workspace::PythonWorkspace::read_signing_key(key_path).await?;
    if !refact_python_kernel::snapshot::verify_with_taint(
        &key, &expected, "python-privacy-ledger-v1", &ledger_identity(workspace).await?,
        &record.signature,
    ) {
        return Err("Python privacy recovery signature did not verify; ledger unchanged".into());
    }
    let path = workspace.join(LEDGER);
    read_optional(&path).await?;
    write_synced(workspace, LEDGER, &copy).await
}

async fn write_synced(workspace: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    super::workspace::atomic_write(&workspace.join(name), bytes).await?;
    super::workspace::sync_dir(workspace)
        .await
        .map_err(|error| format!("the privacy ledger is not durable: {error}"))
}

pub async fn import_parent_ledger(
    artifacts: &Path,
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    zones: &records::DerivedPrivacyZones,
) -> Result<(), String> {
    let workspace = artifacts
        .parent()
        .ok_or("Invalid parent artifacts directory")?;
    let check = workspace.to_path_buf();
    if tokio::task::spawn_blocking(move || super::workspace::run_privacy_pending(&check))
        .await.map_err(|error| error.to_string())? {
        return Err("Parent Python artifacts are awaiting privacy publication".into());
    }
    let ledger = read_ledger(workspace).await?;
    match tokio::fs::symlink_metadata(artifacts).await {
        Ok(meta) if meta.file_type().is_symlink() || is_reparse_point(&meta) => {
            return Err("Linked parent Python artifacts root refused".into());
        }
        Ok(meta) if !meta.is_dir() => {
            return Err("Parent Python artifacts root is not a directory".into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    }
    let root = match tokio::fs::canonicalize(artifacts).await {
        Ok(root) => root,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let Some(entries) = ledger else {
        let mut entries = tokio::fs::read_dir(&root)
            .await
            .map_err(|e| e.to_string())?;
        return if entries
            .next_entry()
            .await
            .map_err(|e| e.to_string())?
            .is_none()
        {
            Ok(())
        } else {
            Err("Parent Python artifacts have no privacy ledger".into())
        };
    };
    let mut imported = Vec::new();
    for (path, zone) in entries {
        if !path.is_absolute() || !(path.starts_with(artifacts) || path.starts_with(&root)) {
            continue;
        }
        let canonical = match tokio::fs::canonicalize(&path).await {
            Ok(path) => path,
            Err(e) if names_no_file(&e) => continue,
            Err(e) => return Err(e.to_string()),
        };
        let Ok(relative) = canonical.strip_prefix(&root) else {
            continue;
        };
        match tokio::fs::symlink_metadata(&canonical).await {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => continue,
            Err(e) if names_no_file(&e) => continue,
            Err(e) => return Err(e.to_string()),
        }
        imported.push((path, zone.clone()));
        imported.push((artifacts.join(relative), zone.clone()));
        imported.push((canonical, zone));
    }
    records::merge_derived_zones(gcx, zones, imported)
}

fn names_no_file(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

async fn bounded_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    bounded_files_if_complete(root)
        .await?
        .ok_or_else(|| "Python data file enumeration limit exceeded".into())
}

async fn bounded_files_if_complete(root: &Path) -> Result<Option<Vec<PathBuf>>, String> {
    let mut files = Vec::new();
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    let mut visits = 0usize;
    while let Some((path, depth)) = pending.pop() {
        visits += 1;
        if visits > 10000 || depth > 4 {
            return Ok(None);
        }
        let meta = tokio::fs::symlink_metadata(&path)
            .await
            .map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || is_reparse_point(&meta) {
            return Err(format!(
                "Linked Python data path refused: {}",
                path.display()
            ));
        }
        if meta.is_file() {
            files.push(path);
        } else if meta.is_dir() {
            let mut entries = tokio::fs::read_dir(&path)
                .await
                .map_err(|e| e.to_string())?;
            while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
                if visits + pending.len() >= 10000 {
                    return Ok(None);
                }
                pending.push((entry.path(), depth + 1));
            }
        } else {
            return Err(format!(
                "Non-regular Python data path refused: {}",
                path.display()
            ));
        }
    }
    files.sort();
    Ok(Some(files))
}

pub(crate) fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

pub async fn run_data_files(run_dir: &Path) -> Result<Vec<PathBuf>, String> {
    bounded_files(run_dir).await
}

pub async fn persist_run_privacy(
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    workspace: &Path,
    run_dir: &Path,
    reads: &[refact_privacy::FileRecord],
    mut paths: Vec<PathBuf>,
    zones: &records::DerivedPrivacyZones,
) -> Result<(), String> {
    paths.extend(run_data_files(run_dir).await?);
    let summary = run_dir.join(super::workspace::RUN_SUMMARY_FILE);
    paths.push(summary.clone());
    let policy = gcx.privacy_policy_load.read().unwrap().policy.clone();
    records::inherit_observed_write_zones(gcx, &policy, reads, paths.iter().cloned(), zones)?;
    if let Some(zone) = records::derived_zone_for_path(gcx, &run_dir.join("run.json"), zones) {
        records::merge_derived_zones(gcx, zones, [(summary, zone)])?;
    }
    save_ledger(workspace, paths, gcx, zones).await
}

#[cfg(test)]
mod native_artifacts_tests {
    use super::*;

    #[tokio::test]
    async fn native_write_does_not_launder_unknown_artifacts_without_runs() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let workspace = temp.path().join("trajectories/python/native");
        let artifacts = workspace.join("artifacts");
        tokio::fs::create_dir_all(&artifacts).await.unwrap();
        tokio::fs::write(artifacts.join("unknown"), "unknown provenance")
            .await
            .unwrap();
        let file = artifacts.join("native");
        tokio::fs::write(&file, "native").await.unwrap();
        reconcile_native_artifact_write(&gcx, &file).await.unwrap();
        assert!(!workspace.join("privacy_ledger.json").exists());
        assert!(
            import_parent_ledger(&artifacts, &gcx, &records::new_derived_privacy_zones())
                .await
                .unwrap_err()
                .contains("no privacy ledger")
        );
    }

    #[tokio::test]
    async fn native_move_carries_static_source_zone_for_files_and_directories() {
        for directory in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let gcx = crate::global_context::tests::make_test_gcx().await;
            *gcx.documents_state.workspace_folders.lock().unwrap() =
                vec![temp.path().to_path_buf()];
            let source = temp.path().join(if directory {
                "source-dir"
            } else {
                "source-only.txt"
            });
            let workspace = temp.path().join("trajectories/python/native");
            let destination = workspace.join("artifacts/moved");
            tokio::fs::create_dir_all(destination.parent().unwrap())
                .await
                .unwrap();
            let (source_file, destination_file) = if directory {
                tokio::fs::create_dir_all(source.join("nested"))
                    .await
                    .unwrap();
                (
                    source.join("nested/source-only.txt"),
                    destination.join("nested/source-only.txt"),
                )
            } else {
                (source.clone(), destination.clone())
            };
            crate::privacy::save_privacy_policy(
                gcx.clone(),
                refact_privacy::PrivacyPolicy {
                    zones: vec![refact_privacy::Zone {
                        name: "restricted".into(),
                        patterns: vec![source_file.to_string_lossy().into_owned()],
                        send_to: vec!["trusted".into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            tokio::fs::write(&source_file, [0xff, 1, 2]).await.unwrap();
            assert_eq!(
                records::observed_file_records_with_derived(
                    &gcx,
                    [source_file.clone()],
                    &records::new_derived_privacy_zones()
                )
                .unwrap()[0]
                    .zone,
                "restricted"
            );
            if directory {
                let moved = moved_source(&gcx, &source, &destination).await.unwrap();
                tokio::fs::rename(&source, &destination).await.unwrap();
                reconcile_native_artifact_move(&gcx, Some(&moved), &destination)
                    .await
                    .unwrap();
            } else {
                crate::tools::file_edit::move_file::move_file(
                    gcx.clone(),
                    None,
                    &source,
                    &destination,
                    false,
                )
                .await
                .unwrap();
            }
            assert!(!source.exists());
            assert_eq!(
                records::observed_file_records_with_derived(
                    &gcx,
                    [destination_file.clone()],
                    &records::new_derived_privacy_zones()
                )
                .unwrap()[0]
                    .zone,
                "normal"
            );
            let entries = read_ledger(&workspace).await.unwrap().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, destination_file);
            assert_eq!(entries[0].1.zone, "restricted");
            let child = records::new_derived_privacy_zones();
            import_parent_ledger(&workspace.join("artifacts"), &gcx, &child)
                .await
                .unwrap();
            assert_eq!(
                records::derived_zone_for_path(&gcx, &destination_file, &child)
                    .unwrap()
                    .zone,
                "restricted"
            );
        }
    }

    #[tokio::test]
    async fn native_write_leaves_missing_ledger_when_artifact_scan_is_too_deep() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let workspace = temp.path().join("trajectories/python/native");
        let artifacts = workspace.join("artifacts");
        tokio::fs::create_dir_all(artifacts.join("one/two/three/four/five"))
            .await
            .unwrap();
        let file = artifacts.join("native");
        tokio::fs::write(&file, "native").await.unwrap();
        reconcile_native_artifact_write(&gcx, &file).await.unwrap();
        assert!(!workspace.join("privacy_ledger.json").exists());
    }

    #[tokio::test]
    async fn native_move_carries_source_derived_zone_to_destination() {
        let temp = tempfile::tempdir().unwrap();
        move_carries_source_derived_zone(temp.path()).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_move_under_a_linked_parent_carries_source_derived_zone() {
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::create_dir(temp.path().join("private"))
            .await
            .unwrap();
        std::os::unix::fs::symlink(temp.path().join("private"), temp.path().join("var")).unwrap();
        move_carries_source_derived_zone(&temp.path().join("var")).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_move_through_a_lexical_alias_carries_a_label_kept_under_the_canonical_path() {
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::create_dir(temp.path().join("private"))
            .await
            .unwrap();
        std::os::unix::fs::symlink(temp.path().join("private"), temp.path().join("alias")).unwrap();
        let base = temp.path().join("alias");
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let session = crate::chat::types::ChatSession::new("canonical-actor".into());
        let zones = session.derived_privacy_zones.clone();
        app.chat.sessions.write().await.insert(
            "canonical-actor".into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        );
        let source = base.join("source");
        let workspace = base.join("trajectories/python/native");
        let destination = workspace.join("artifacts/moved");
        tokio::fs::create_dir_all(destination.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&source, "sensitive").await.unwrap();
        let canonical = std::fs::canonicalize(&source).unwrap();
        assert_ne!(canonical, source);
        zones.write().unwrap().insert(
            canonical,
            records::DerivedZone {
                zone: "blocked".into(),
                origin: Some("original".into()),
            },
        );
        crate::file_activity::TOOL_ACTOR
            .scope("canonical-actor".into(), async {
                crate::tools::file_edit::move_file::move_file(
                    gcx.clone(),
                    Some("canonical-actor"),
                    &source,
                    &destination,
                    false,
                )
                .await
                .unwrap();
            })
            .await;
        let entries = read_ledger(&workspace).await.unwrap().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].0, destination);
        assert_eq!(entries[0].1.zone, "blocked");
        assert_eq!(entries[0].1.origin.as_deref(), Some("original"));
    }

    async fn move_carries_source_derived_zone(base: &Path) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let session = crate::chat::types::ChatSession::new("move-actor".into());
        let zones = session.derived_privacy_zones.clone();
        app.chat.sessions.write().await.insert(
            "move-actor".into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        );
        let source = base.join("source");
        let workspace = base.join("trajectories/python/native");
        let destination = workspace.join("artifacts/moved");
        tokio::fs::create_dir_all(destination.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&source, "sensitive").await.unwrap();
        zones.write().unwrap().insert(
            source.clone(),
            records::DerivedZone {
                zone: "blocked".into(),
                origin: Some("original".into()),
            },
        );
        crate::file_activity::TOOL_ACTOR
            .scope("move-actor".into(), async {
                crate::tools::file_edit::move_file::move_file(
                    gcx.clone(),
                    Some("move-actor"),
                    &source,
                    &destination,
                    false,
                )
                .await
                .unwrap();
            })
            .await;
        assert!(!source.exists());
        let entries = read_ledger(&workspace).await.unwrap().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, destination);
        assert_eq!(entries[0].1.zone, "blocked");
        assert_eq!(entries[0].1.origin.as_deref(), Some("original"));
        let fresh = records::new_derived_privacy_zones();
        restore_ledger(&workspace, &gcx, &fresh).await.unwrap();
        let canonical = std::fs::canonicalize(&destination).unwrap();
        for spelling in [&destination, &canonical] {
            assert_eq!(
                records::derived_zone_for_path(&gcx, spelling, &fresh).map(|zone| zone.zone),
                Some("blocked".to_string()),
                "{spelling:?}"
            );
        }
    }

    #[tokio::test]
    async fn artifacts_native_write_saves_actor_derived_zone() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let session = crate::chat::types::ChatSession::new("native-actor".into());
        let zones = session.derived_privacy_zones.clone();
        app.chat.sessions.write().await.insert(
            "native-actor".into(),
            std::sync::Arc::new(tokio::sync::Mutex::new(session)),
        );
        let workspace = temp.path().join("trajectories/python/native");
        let file = workspace.join("artifacts/file");
        tokio::fs::create_dir_all(file.parent().unwrap())
            .await
            .unwrap();
        zones.write().unwrap().insert(
            file.clone(),
            records::DerivedZone {
                zone: "blocked".into(),
                origin: Some("source".into()),
            },
        );
        crate::file_activity::TOOL_ACTOR
            .scope("native-actor".into(), async {
                crate::tools::file_edit::auxiliary::write_file_with_intent(
                    gcx.clone(),
                    &file,
                    &"derived".into(),
                    false,
                    None,
                    crate::file_activity::WriteIntent::Create,
                )
                .await
                .unwrap();
            })
            .await;
        let entries = read_ledger(&workspace).await.unwrap().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, file);
        assert_eq!(entries[0].1.zone, "blocked");
        assert_eq!(entries[0].1.origin.as_deref(), Some("source"));
    }

    #[tokio::test]
    async fn artifacts_native_write_ledger_preserves_fail_closed_runs_and_existing_zones() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let workspace = temp.path().join("trajectories/python/native");
        let artifacts = workspace.join("artifacts");
        tokio::fs::create_dir_all(&artifacts).await.unwrap();
        let file = artifacts.join("file.txt");
        crate::tools::file_edit::auxiliary::write_file_with_intent(
            gcx.clone(),
            &file,
            &"native".into(),
            false,
            None,
            crate::file_activity::WriteIntent::Create,
        )
        .await
        .unwrap();
        assert!(workspace.join("privacy_ledger.json").is_file());
        import_parent_ledger(&artifacts, &gcx, &records::new_derived_privacy_zones())
            .await
            .unwrap();
        let zone = records::DerivedZone {
            zone: "blocked".into(),
            origin: Some("source".into()),
        };
        let zones = records::new_derived_privacy_zones();
        records::merge_derived_zones(&gcx, &zones, [(file.clone(), zone)]).unwrap();
        save_ledger(&workspace, [file.clone()], &gcx, &zones).await.unwrap();
        crate::tools::file_edit::auxiliary::write_file_with_intent(
            gcx.clone(),
            &file,
            &"updated".into(),
            false,
            None,
            crate::file_activity::WriteIntent::Contextual,
        )
        .await
        .unwrap();
        let entries = read_ledger(&workspace).await.unwrap().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.zone, "blocked");
        let child = records::new_derived_privacy_zones();
        import_parent_ledger(&artifacts, &gcx, &child)
            .await
            .unwrap();
        assert_eq!(
            records::derived_zone_for_path(&gcx, &file, &child)
                .unwrap()
                .zone,
            "blocked"
        );
        for name in [LEDGER, LEDGER_DIGEST].into_iter().chain(RECOVERY_LEDGERS) {
            match tokio::fs::remove_file(workspace.join(name)).await {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => panic!("{name}: {error}"),
            }
        }
        tokio::fs::create_dir_all(workspace.join("runs/prior-run"))
            .await
            .unwrap();
        crate::tools::file_edit::auxiliary::write_file_with_intent(
            gcx.clone(),
            &file,
            &"after run".into(),
            false,
            None,
            crate::file_activity::WriteIntent::Contextual,
        )
        .await
        .unwrap();
        assert!(!workspace.join("privacy_ledger.json").exists());
        assert!(import_parent_ledger(&artifacts, &gcx, &child)
            .await
            .unwrap_err()
            .contains("no privacy ledger"));
    }
}

static LEDGER_WRITE: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[tokio::test]
    async fn python_recovery_repairs_an_interrupted_publication_without_losing_external_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        tokio::fs::create_dir(&workspace).await.unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            tmp.path().join("cache"), tmp.path().join("config"),
        ).await;
        let zones = records::new_derived_privacy_zones();
        save_ledger(&workspace, [], &gcx, &zones).await.unwrap();
        let external = tmp.path().join("external.txt");
        tokio::fs::write(&external, b"sensitive data").await.unwrap();
        records::merge_derived_zones(&gcx, &zones, [(external.clone(), records::DerivedZone {
            zone: "blocked".into(), origin: None,
        })]).unwrap();
        super::super::workspace::arm_save_fault(&workspace, "ledger_before_primary");
        let error = save_ledger(&workspace, [external.clone()], &gcx, &zones).await.unwrap_err();
        assert!(error.contains("disk-full"), "{error}");
        assert_eq!(tokio::fs::read(workspace.join(LEDGER)).await.unwrap(), b"[]");
        let fresh = records::new_derived_privacy_zones();
        assert!(restore_ledger(&workspace, &gcx, &fresh).await.is_err());
        repair_ledger(&workspace, &gcx.config_dir.join("python_state.key")).await.unwrap();
        restore_ledger(&workspace, &gcx, &fresh).await.unwrap();
        assert_eq!(records::derived_zone_for_path(&gcx, &external, &fresh).unwrap().zone, "blocked");
    }

    #[tokio::test]
    async fn python_recovery_rejects_missing_or_unauthenticated_recovery_data() {
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("signing.key");
        let path = tmp.path().join(LEDGER);
        tokio::fs::write(&path, b"").await.unwrap();
        assert!(repair_ledger(tmp.path(), &key).await.unwrap_err().contains("No verified"));
        assert!(!key.exists());
        super::super::workspace::PythonWorkspace::signing_key(&key).await.unwrap();
        let fake = LedgerRecovery { signature: "0".repeat(64), entries: Vec::new() };
        tokio::fs::write(tmp.path().join(LEDGER_DIGEST), format!("0:{}", ledger_digest(b"[]"))).await.unwrap();
        tokio::fs::write(tmp.path().join(RECOVERY_LEDGERS[0]), serde_json::to_vec(&fake).unwrap())
            .await.unwrap();
        assert!(repair_ledger(tmp.path(), &key).await.unwrap_err().contains("signature did not verify"));
        assert!(tokio::fs::read(path).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn python_recovery_rejects_a_signed_but_stale_copy_when_primary_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path();
        let key = workspace.join("signing.key");
        write_fork_ledger(workspace, vec![], &key).await.unwrap();
        let stale = tokio::fs::read(workspace.join(RECOVERY_LEDGERS[0])).await.unwrap();
        let entries = vec![(workspace.join("external"), records::DerivedZone {
            zone: "blocked".into(), origin: None,
        })];
        let _backing = lock_ledger_backing(workspace).await.unwrap();
        write_ledger_locked(workspace, entries, &key).await.unwrap();
        drop(_backing);
        let backup = workspace.join(RECOVERY_LEDGERS[1]);
        let current = tokio::fs::read(&backup).await.unwrap();
        let primary = workspace.join(LEDGER);
        tokio::fs::write(&backup, stale).await.unwrap();
        tokio::fs::write(&primary, b"").await.unwrap();
        let error = repair_ledger(workspace, &key).await.unwrap_err();
        assert!(error.contains("not the current generation"), "{error}");
        assert!(tokio::fs::read(&primary).await.unwrap().is_empty());
        tokio::fs::write(backup, current).await.unwrap();
        tokio::fs::remove_file(primary).await.unwrap();
        repair_ledger(workspace, &key).await.unwrap();
        assert_eq!(read_ledger(workspace).await.unwrap().unwrap()[0].1.zone, "blocked");
    }
}

fn ledger_lock() -> &'static tokio::sync::Mutex<()> {
    LEDGER_WRITE.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn lock_ledger_backing(workspace: &Path) -> Result<std::fs::File, String> {
    crate::chat::trajectories::lock_trajectory_backing(&workspace.join("privacy_ledger_transaction"))
        .await
        .map_err(|error| format!("Cannot lock Python privacy ledger: {error}"))
}

pub(crate) async fn reconcile_native_artifact_write(
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    path: &Path,
) -> Result<(), String> {
    reconcile_native_artifact_move(gcx, None, path).await
}

fn artifacts_root(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| {
        p.file_name().is_some_and(|n| n == "artifacts")
            && p.parent()
                .and_then(Path::parent)
                .is_some_and(|p| p.file_name().is_some_and(|n| n == "python"))
            && super::workspace::is_python_workspace_path(p)
    })
}

async fn actor_zones(
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
) -> records::DerivedPrivacyZones {
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let session = match crate::file_activity::current_actor() {
        Some(actor) => app.chat.sessions.read().await.get(&actor).cloned(),
        None => None,
    };
    match session {
        Some(session) => session.lock().await.derived_privacy_zones.clone(),
        None => records::new_derived_privacy_zones(),
    }
}

/// A native move's source as it was before the rename: for each file below it (an empty path
/// for a file) the derived zones and the classification found under its given and its
/// canonical spelling, which the rename makes unreachable.
pub(crate) struct MovedSource {
    path: PathBuf,
    files: Vec<(
        PathBuf,
        Vec<records::DerivedZone>,
        Vec<refact_privacy::FileRecord>,
    )>,
}

/// Reads the source's labels before a native move renames it; only a move into a Python
/// artifacts folder needs them.
pub(crate) async fn moved_source(
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    source: &Path,
    destination: &Path,
) -> Result<MovedSource, String> {
    let mut moved = MovedSource {
        path: source.to_path_buf(),
        files: vec![],
    };
    if artifacts_root(destination).is_none() {
        return Ok(moved);
    }
    let files = match tokio::fs::symlink_metadata(source).await {
        Ok(meta) if meta.is_dir() => bounded_files_if_complete(source)
            .await
            .ok()
            .flatten()
            .unwrap_or_default(),
        Ok(_) => vec![source.to_path_buf()],
        Err(_) => vec![],
    };
    let zones = actor_zones(gcx).await;
    for file in files {
        let relative = file
            .strip_prefix(source)
            .map_err(|e| e.to_string())?
            .to_path_buf();
        let mut spellings = vec![file.clone()];
        spellings.extend(tokio::fs::canonicalize(&file).await.ok());
        let derived = spellings
            .iter()
            .filter_map(|spelling| records::derived_zone_for_path(gcx, spelling, &zones))
            .collect();
        let reads = records::observed_file_records_with_derived(gcx, spellings, &zones)?;
        moved.files.push((relative, derived, reads));
    }
    Ok(moved)
}

pub(crate) async fn reconcile_native_artifact_move(
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    source: Option<&MovedSource>,
    path: &Path,
) -> Result<(), String> {
    let Some(artifacts) = artifacts_root(path) else {
        return Ok(());
    };
    let chat_id = artifacts
        .parent()
        .and_then(Path::file_name)
        .and_then(|id| id.to_str())
        .ok_or("Invalid native artifact chat id")?;
    crate::chat::trajectories::validate_trajectory_id(chat_id).map_err(|e| e.message)?;
    if chat_id.len() > 128
        || !chat_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("Invalid native artifact chat id".into());
    }
    super::workspace::artifact_path_checked(artifacts, path).await?;
    let workspace = artifacts.parent().ok_or("Invalid artifact workspace")?;
    let paths = if tokio::fs::symlink_metadata(path)
        .await
        .map_err(|e| e.to_string())?
        .is_dir()
    {
        bounded_files(path).await?
    } else {
        vec![path.to_path_buf()]
    };
    let zones = actor_zones(gcx).await;
    let _guard = ledger_lock().lock().await;
    let _backing = lock_ledger_backing(workspace).await?;
    let ledger = workspace.join(LEDGER);
    match tokio::fs::symlink_metadata(&ledger).await {
        Ok(meta) if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_file() => {
            return Err("Native artifact privacy ledger is not a real file".into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if bounded_files_if_complete(artifacts)
                .await?
                .is_none_or(|files| files.iter().any(|file| !paths.contains(file)))
            {
                return Ok(());
            }
            let runs = workspace.join("runs");
            match tokio::fs::symlink_metadata(&runs).await {
                Ok(meta)
                    if meta.file_type().is_symlink()
                        || is_reparse_point(&meta)
                        || !meta.is_dir() =>
                {
                    return Err("Native artifact runs directory is not a real directory".into());
                }
                Ok(_) => {
                    if tokio::fs::read_dir(&runs)
                        .await
                        .map_err(|e| e.to_string())?
                        .next_entry()
                        .await
                        .map_err(|e| e.to_string())?
                        .is_some()
                    {
                        return Ok(());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(e) => return Err(e.to_string()),
    }
    if let Some(source) = source {
        let policy = gcx.privacy_policy_load.read().unwrap().policy.clone();
        let mappings =
            crate::files_correction::registered_worktree_path_mappings(gcx.cache_dir.as_path());
        for destination in &paths {
            let relative = destination.strip_prefix(path).map_err(|e| e.to_string())?;
            let (derived, reads) = match source.files.iter().find(|(r, _, _)| r == relative) {
                Some((_, derived, reads)) => (derived.clone(), reads.clone()),
                None => {
                    let original = if relative.as_os_str().is_empty() {
                        source.path.clone()
                    } else {
                        source.path.join(relative)
                    };
                    (
                        records::derived_zone_for_path(gcx, &original, &zones)
                            .into_iter()
                            .collect(),
                        records::observed_file_records_with_derived(gcx, [original], &zones)?,
                    )
                }
            };
            for zone in derived {
                records::merge_derived_zones(
                    gcx,
                    &zones,
                    records::record_path_candidates(gcx, destination, &mappings)
                        .into_iter()
                        .map(|spelling| (spelling, zone.clone())),
                )?;
            }
            records::inherit_observed_write_zones(
                gcx,
                &policy,
                &reads,
                [destination.clone()],
                &zones,
            )?;
        }
    }
    save_ledger_locked(workspace, paths, gcx, &zones).await
}

pub async fn save_ledger(
    workspace: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    zones: &records::DerivedPrivacyZones,
) -> Result<(), String> {
    let _guard = ledger_lock().lock().await;
    let _backing = lock_ledger_backing(workspace).await?;
    save_ledger_locked(workspace, paths, gcx, zones).await
}

async fn save_ledger_locked(
    workspace: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
    gcx: &std::sync::Arc<crate::global_context::GlobalContext>,
    zones: &records::DerivedPrivacyZones,
) -> Result<(), String> {
    let mut entries = read_ledger_locked(workspace).await?.unwrap_or_default();
    for path in paths {
        if let Some(zone) = records::derived_zone_for_path(gcx, &path, zones) {
            entries.retain(|(p, _)| p != &path);
            entries.push((path, zone));
        }
    }
    if entries.len() > 10000 {
        return Err("Python privacy ledger exceeds 10000 entries".into());
    }
    write_ledger_locked(workspace, entries, &gcx.config_dir.join("python_state.key")).await
}

pub(crate) async fn write_fork_ledger(workspace: &Path, entries: Ledger, key_path: &Path) -> Result<(), String> {
    let _guard = ledger_lock().lock().await;
    let _backing = lock_ledger_backing(workspace).await?;
    if read_ledger_locked(workspace).await?.is_some() {
        return Err("Destination already has a Python privacy ledger".into());
    }
    write_ledger_locked(workspace, entries, key_path).await
}

async fn write_ledger_locked(workspace: &Path, entries: Ledger, key_path: &Path) -> Result<(), String> {
    let bytes = serde_json::to_vec(&entries).map_err(|error| error.to_string())?;
    let digest = ledger_digest(&bytes);
    let key = super::workspace::PythonWorkspace::signing_key(key_path).await?;
    let signature = refact_python_kernel::snapshot::sign_with_taint(
        &key, &digest, "python-privacy-ledger-v1", &ledger_identity(workspace).await?,
    );
    let record = serde_json::to_vec(&LedgerRecovery { signature, entries })
        .map_err(|error| error.to_string())?;
    let slot = current_ledger(workspace).await?.map_or(0, |(slot, _)| 1 - slot);
    let backup = workspace.join(RECOVERY_LEDGERS[slot]);
    super::workspace::atomic_write(&backup, &record).await?;
    if let Err(error) = super::workspace::sync_dir(workspace).await {
        tokio::fs::remove_file(&backup).await.map_err(|cleanup| {
            format!("the privacy ledger is not durable: {error}; cannot remove staged copy: {cleanup}")
        })?;
        return Err(format!("the privacy ledger is not durable: {error}"));
    }
    write_synced(workspace, LEDGER_DIGEST, format!("{slot}:{digest}").as_bytes()).await?;
    if super::workspace::interrupted(workspace, "ledger_before_primary") {
        return Err("Injected disk-full error before Python ledger publication".into());
    }
    write_synced(workspace, LEDGER, &bytes).await
}

pub async fn written_files(
    writes: &BTreeMap<String, u64>,
    captures: &BTreeMap<String, WriteOriginal>,
    renames: &BTreeMap<String, String>,
    run_dir: &Path,
) -> Result<Vec<Value>, String> {
    written_files_budget(writes, captures, renames, run_dir, 256 * 1024).await
}
pub async fn written_files_budget(
    writes: &BTreeMap<String, u64>,
    captures: &BTreeMap<String, WriteOriginal>,
    renames: &BTreeMap<String, String>,
    run_dir: &Path,
    budget: usize,
) -> Result<Vec<Value>, String> {
    let (files, spilled) = collect_written_files(writes, captures, renames, budget, |_| true).await?;
    for (name, bytes) in spilled {
        super::workspace::atomic_write(&run_dir.join(name), &bytes).await?;
    }
    Ok(files)
}

pub(crate) async fn collect_written_files(
    writes: &BTreeMap<String, u64>,
    captures: &BTreeMap<String, WriteOriginal>,
    renames: &BTreeMap<String, String>,
    mut budget: usize,
    visible: impl Fn(&String) -> bool,
) -> Result<(Vec<Value>, Vec<(String, Vec<u8>)>), String> {
    let mut files = Vec::new();
    let mut spilled = Vec::new();
    let mut spill_budget: usize = 8 * 1024 * 1024;

    for (path, bytes) in writes {
        if renames.values().any(|dst| dst == path) {
            continue;
        }
        let chunks = if let Some(dst) = renames.get(path) {
            let mut chunks = captured_diff(dst, captures.get(path)).await;
            for chunk in &mut chunks {
                chunk.file_name = path.clone();
                chunk.file_name_rename = Some(dst.clone());
                chunk.file_action = "rename".into();
            }
            if chunks.is_empty()
                && (entry_only(Path::new(dst)).await || text(Path::new(dst)).await.is_some())
            {
                chunks.push(DiffChunk {
                    file_name: path.clone(),
                    file_name_rename: Some(dst.clone()),
                    file_action: "rename".into(),
                    ..Default::default()
                });
            }
            chunks
        } else {
            captured_diff(path, captures.get(path)).await
        };
        let encoded = serde_json::to_vec(&chunks).map_err(|e| e.to_string())?;
        let mut note = Value::Null;
        let inline = visible(path) && renames.get(path).is_none_or(&visible);
        let diffs = if chunks.is_empty() {
            json!([])
        } else if inline && encoded.len() <= budget {
            budget -= encoded.len();
            json!(chunks)
        } else if encoded.len() <= spill_budget {
            spill_budget -= encoded.len();
            let name = format!("diff-{}.json", files.len());
            note = json!(format!("Diff is in the run directory: {name}"));
            spilled.push((name, encoded));
            json!([])
        } else {
            note = json!("Diff exceeds the run's file storage budget");
            json!([])
        };
        files.push(json!({"path":path,"bytes":bytes,"diffs":diffs,"note":note}));
    }
    Ok((files, spilled))
}
/// An entry that is there but is not a regular file: a link or a folder changes as an entry,
/// and nothing behind it is read.
async fn entry_only(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|meta| !meta.is_file())
}
/// The text of a regular file of at most 2 MiB; a link is never followed.
async fn text(path: &Path) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let meta = tokio::fs::symlink_metadata(path).await.ok()?;
    if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
        return None;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    let mut bytes = Vec::new();
    options
        .open(path)
        .await
        .ok()?
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > 2 * 1024 * 1024 || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}
async fn captured_diff(path: &str, original: Option<&WriteOriginal>) -> Vec<DiffChunk> {
    let path = Path::new(path);
    let before = match original {
        Some(WriteOriginal::Missing) => String::new(),
        Some(WriteOriginal::File {
            capture_path,
        }) => match text(Path::new(capture_path)).await {
            Some(s) => s,
            None => return vec![],
        },
        _ => return vec![],
    };
    let after = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.is_file() => match text(path).await {
            Some(s) => Some(s),
            None => return vec![],
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        _ => return vec![],
    };
    if matches!(original, Some(WriteOriginal::Missing)) {
        return vec![DiffChunk {
            file_name: path.to_string_lossy().into_owned(),
            file_action: "add".into(),
            line1: 1,
            line2: 1,
            lines_add: after.unwrap_or_default(),
            ..Default::default()
        }];
    }
    let Some(after) = after else {
        return vec![DiffChunk {
            file_name: path.to_string_lossy().into_owned(),
            file_action: "remove".into(),
            line1: 1,
            line2: before.lines().count() + 1,
            lines_remove: before,
            ..Default::default()
        }];
    };
    crate::tools::file_edit::auxiliary::convert_edit_to_diffchunks(
        path.to_path_buf(),
        &before,
        &after,
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parent_import_is_confined_monotonic_and_enforces_destination_privacy() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("parent");
        let artifacts = workspace.join("artifacts");
        std::fs::create_dir_all(&artifacts).unwrap();
        let artifacts = dunce::canonicalize(artifacts).unwrap();
        let guarded = artifacts.join("guarded.txt");
        let stricter = artifacts.join("stricter.txt");
        let outside = temp.path().join("parentx.txt");
        for path in [&guarded, &stricter, &outside] {
            std::fs::write(path, "derived secret").unwrap();
        }
        let gcx = crate::global_context::tests::make_test_gcx().await;
        gcx.privacy_policy_load.write().unwrap().policy =
            std::sync::Arc::new(refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "restricted".into(),
                    patterns: vec!["source-only.txt".into()],
                    send_to: vec!["trusted".into()],
                    ..Default::default()
                }],
                ..Default::default()
            });
        let label = |zone: &str| records::DerivedZone {
            zone: zone.into(),
            origin: Some("source-only.txt".into()),
        };
        let entries = vec![
            (guarded.clone(), label("restricted")),
            (stricter.clone(), label("normal")),
            (outside.clone(), label("restricted")),
        ];
        std::fs::write(
            workspace.join("privacy_ledger.json"),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();
        let child = records::new_derived_privacy_zones();
        child
            .write()
            .unwrap()
            .insert(stricter.clone(), label("blocked"));
        import_parent_ledger(&artifacts, &gcx, &child)
            .await
            .unwrap();
        assert_eq!(child.read().unwrap()[&stricter].zone, "blocked");
        assert!(!child.read().unwrap().contains_key(&outside));
        let classified =
            records::observed_file_records_with_derived(&gcx, [guarded.clone()], &child).unwrap();
        assert_eq!(classified[0].zone, "restricted");
        let mut message = ChatMessage::new("tool".into(), "derived secret".into());
        records::apply_shell_observation(
            &gcx,
            "cat guarded.txt",
            &artifacts,
            &records::provider_destination("untrusted/model"),
            refact_exec::ObservationStatus::Observed(refact_exec::ObservedAccess {
                reads: vec![guarded],
                writes: vec![],
            }),
            &child,
            &mut message,
        )
        .await
        .unwrap();
        assert_eq!(message.extra["privacy_shell"]["withheld"], true);
        restore_ledger(&workspace, &gcx, &child).await.unwrap();
        assert_eq!(child.read().unwrap()[&stricter].zone, "blocked");
        std::fs::write(workspace.join("privacy_ledger.json"), "malformed").unwrap();
        assert!(
            import_parent_ledger(&artifacts, &gcx, &records::new_derived_privacy_zones())
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(workspace.join("privacy_ledger.json")).unwrap(),
            b"malformed"
        );
        std::fs::remove_file(workspace.join("privacy_ledger.json")).unwrap();
        assert!(import_parent_ledger(&artifacts, &gcx, &child)
            .await
            .is_err());
        std::fs::remove_file(artifacts.join("guarded.txt")).unwrap();
        std::fs::remove_file(artifacts.join("stricter.txt")).unwrap();
        import_parent_ledger(&artifacts, &gcx, &child)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn parent_import_labels_plain_paths_without_scanning_deep_artifacts() {
        let temp = tempfile::tempdir().unwrap();
        let artifacts = temp.path().join("parent/artifacts");
        let lexical = artifacts.join("deep/normal/artifact/tree/beyond/scan/file.txt");
        std::fs::create_dir_all(lexical.parent().unwrap()).unwrap();
        std::fs::write(&lexical, "secret").unwrap();
        let canonical = std::fs::canonicalize(&lexical).unwrap();
        std::fs::write(
            artifacts.parent().unwrap().join("privacy_ledger.json"),
            serde_json::to_vec(&vec![(
                canonical.clone(),
                records::DerivedZone {
                    zone: "blocked".into(),
                    origin: Some("source.txt".into()),
                },
            )])
            .unwrap(),
        )
        .unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zones = records::new_derived_privacy_zones();
        import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap();
        let zones = zones.read().unwrap();
        for path in [&canonical, &lexical] {
            assert_eq!(zones[path].zone, "blocked");
            assert_eq!(zones[path].origin.as_deref(), Some("source.txt"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_import_labels_lexically_aliased_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let actual = temp.path().join("actual");
        std::fs::create_dir_all(actual.join("parent/artifacts")).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let artifacts = alias.join("parent/artifacts");
        let lexical = artifacts.join("file.txt");
        std::fs::write(&lexical, "secret").unwrap();
        let canonical = std::fs::canonicalize(&lexical).unwrap();
        assert_ne!(canonical, lexical);
        std::fs::write(
            artifacts.parent().unwrap().join("privacy_ledger.json"),
            serde_json::to_vec(&vec![(
                canonical.clone(),
                records::DerivedZone {
                    zone: "blocked".into(),
                    origin: Some("source.txt".into()),
                },
            )])
            .unwrap(),
        )
        .unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zones = records::new_derived_privacy_zones();
        import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap();
        let zones = zones.read().unwrap();
        for path in [&canonical, &lexical] {
            assert_eq!(zones[path].zone, "blocked");
            assert_eq!(zones[path].origin.as_deref(), Some("source.txt"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_import_labels_confined_links_skips_escapes_and_refuses_linked_root() {
        let temp = tempfile::tempdir().unwrap();
        let artifacts = temp.path().join("parent/artifacts");
        std::fs::create_dir_all(&artifacts).unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), "secret").unwrap();
        std::fs::write(artifacts.join("regular"), "secret").unwrap();
        std::os::unix::fs::symlink("regular", artifacts.join("linked-file")).unwrap();
        std::os::unix::fs::symlink(&outside, artifacts.join("escape")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), artifacts.join("escaping-file"))
            .unwrap();
        let entries: Vec<_> = [
            "linked-file",
            "escape/secret",
            "escaping-file",
            "missing",
            "regular/child",
        ]
        .into_iter()
        .map(|name| {
            (
                artifacts.join(name),
                records::DerivedZone {
                    zone: "blocked".into(),
                    origin: None,
                },
            )
        })
        .collect();
        std::fs::write(
            artifacts.parent().unwrap().join("privacy_ledger.json"),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zones = records::new_derived_privacy_zones();
        import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap();
        let expected: std::collections::HashSet<PathBuf> = [
            artifacts.join("linked-file"),
            artifacts.join("regular"),
            std::fs::canonicalize(artifacts.join("regular")).unwrap(),
        ]
        .into_iter()
        .collect();
        {
            let zones = zones.read().unwrap();
            assert_eq!(
                zones
                    .keys()
                    .cloned()
                    .collect::<std::collections::HashSet<_>>(),
                expected
            );
            assert!(zones.values().all(|zone| zone.zone == "blocked"));
        }
        let linked_root = artifacts.parent().unwrap().join("linked-artifacts");
        std::os::unix::fs::symlink(&artifacts, &linked_root).unwrap();
        let error = import_parent_ledger(&linked_root, &gcx, &zones)
            .await
            .unwrap_err();
        assert!(error.contains("artifacts root refused"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_import_preserves_safe_original_ledger_alias() {
        let temp = tempfile::tempdir().unwrap();
        let artifacts = temp.path().join("parent/artifacts");
        std::fs::create_dir_all(artifacts.join("real")).unwrap();
        std::fs::write(artifacts.join("real/file.txt"), "secret").unwrap();
        std::os::unix::fs::symlink("real", artifacts.join("alias")).unwrap();
        let original = artifacts.join("alias/file.txt");
        let canonical = std::fs::canonicalize(&original).unwrap();
        std::fs::write(
            artifacts.parent().unwrap().join("privacy_ledger.json"),
            serde_json::to_vec(&vec![(
                original.clone(),
                records::DerivedZone {
                    zone: "blocked".into(),
                    origin: None,
                },
            )])
            .unwrap(),
        )
        .unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zones = records::new_derived_privacy_zones();
        import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap();
        let zones = zones.read().unwrap();
        for path in [original, canonical, artifacts.join("real/file.txt")] {
            assert_eq!(zones[&path].zone, "blocked");
        }
    }

    #[tokio::test]
    async fn parent_without_ledger_requires_no_direct_entries() {
        let temp = tempfile::tempdir().unwrap();
        let artifacts = temp.path().join("artifacts");
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zones = records::new_derived_privacy_zones();
        import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap();
        std::fs::create_dir(&artifacts).unwrap();
        import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap();
        std::fs::create_dir(artifacts.join("empty-directory")).unwrap();
        let error = import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap_err();
        assert!(error.contains("no privacy ledger"), "{error}");
        std::fs::remove_dir(artifacts.join("empty-directory")).unwrap();
        std::fs::remove_dir(&artifacts).unwrap();
        std::fs::write(&artifacts, "not a directory").unwrap();
        let error = import_parent_ledger(&artifacts, &gcx, &zones)
            .await
            .unwrap_err();
        assert!(error.contains("not a directory"), "{error}");
    }

    #[tokio::test]
    async fn planned_summary_privacy_is_saved_before_summary_exists() {
        let temp = tempfile::tempdir().unwrap();
        let run = temp.path().join("runs/one");
        std::fs::create_dir_all(&run).unwrap();
        super::super::workspace::write_running_run_json(&run, "one", 1, false, &Value::Null)
            .await
            .unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zones = records::new_derived_privacy_zones();
        let read = refact_privacy::FileRecord {
            path: "source.txt".into(),
            zone: "blocked".into(),
            attribution: refact_privacy::Attribution::Observed,
        };
        persist_run_privacy(&gcx, temp.path(), &run, &[read], vec![], &zones)
            .await
            .unwrap();
        let summary = run.join(super::super::workspace::RUN_SUMMARY_FILE);
        assert!(!summary.exists());
        let metadata: Value =
            serde_json::from_slice(&std::fs::read(run.join("run.json")).unwrap()).unwrap();
        assert_eq!(metadata["status"], "running");
        let entries = read_ledger(temp.path()).await.unwrap().unwrap();
        for path in [run.join("run.json"), summary] {
            let zone = &entries.iter().find(|(entry, _)| entry == &path).unwrap().1;
            assert_eq!(zone.zone, "blocked");
            assert_eq!(zone.origin.as_deref(), Some("source.txt"));
        }
    }

    #[tokio::test]
    async fn complete_run_files_are_labeled_persisted_and_refreshed() {
        let temp = tempfile::tempdir().unwrap();
        let run = temp.path().join("runs/one");
        let names = [
            "code.py",
            "stdout.txt",
            "result.json",
            "run.json",
            "summary.json",
            "diff-0.json",
            "captures/original",
            "calls/one.json",
            "displays/one.json",
        ];
        for name in names {
            let path = run.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "secret").unwrap();
        }
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zones = records::new_derived_privacy_zones();
        let policy = gcx.privacy_policy_load.read().unwrap().policy.clone();
        let read = refact_privacy::FileRecord {
            path: "secret".into(),
            zone: "blocked".into(),
            attribution: refact_privacy::Attribution::Observed,
        };
        let paths = run_data_files(&run).await.unwrap();
        assert_eq!(paths.len(), names.len());
        records::inherit_observed_write_zones(&gcx, &policy, &[read], paths.clone(), &zones)
            .unwrap();
        save_ledger(temp.path(), paths.clone(), &gcx, &zones)
            .await
            .unwrap();
        let restored = records::new_derived_privacy_zones();
        restore_ledger(temp.path(), &gcx, &restored).await.unwrap();
        for path in &paths {
            assert_eq!(restored.read().unwrap()[path].zone, "blocked");
        }
        let capture = run.join("captures/original");
        std::fs::write(&capture, "later contents").unwrap();
        save_ledger(temp.path(), [capture.clone()], &gcx, &restored)
            .await
            .unwrap();
        let entries = read_ledger(temp.path()).await.unwrap().unwrap();
        assert_eq!(
            entries.iter().filter(|(path, _)| path == &capture).count(),
            1
        );
        assert_eq!(
            entries
                .iter()
                .find(|(path, _)| path == &capture)
                .unwrap()
                .1
                .zone,
            "blocked"
        );
        std::fs::create_dir_all(run.join("too/deep/for/a/scan")).unwrap();
        assert!(run_data_files(&run).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_file_enumeration_rejects_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("missing", temp.path().join("capture")).unwrap();
        assert!(run_data_files(temp.path()).await.is_err());
    }

    #[tokio::test]
    async fn capture_diffs_cover_modified_deleted_renamed_binary_and_budget() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        tokio::fs::write(&original, "before\n").await.unwrap();
        let mut writes = BTreeMap::new();
        let mut captures = BTreeMap::new();
        for name in ["modified", "deleted", "renamed", "binary", "large"] {
            let path = temp.path().join(name).to_string_lossy().into_owned();
            writes.insert(path.clone(), 1);
            captures.insert(
                path,
                WriteOriginal::File {
                    capture_path: original.to_string_lossy().into_owned(),
                },
            );
        }
        tokio::fs::write(temp.path().join("modified"), "after\n")
            .await
            .unwrap();
        tokio::fs::write(temp.path().join("destination"), "after\n")
            .await
            .unwrap();
        tokio::fs::write(temp.path().join("binary"), [0, 1])
            .await
            .unwrap();
        tokio::fs::write(temp.path().join("large"), "x".repeat(300_000))
            .await
            .unwrap();
        let renames = BTreeMap::from([(
            temp.path().join("renamed").to_string_lossy().into_owned(),
            temp.path()
                .join("destination")
                .to_string_lossy()
                .into_owned(),
        )]);
        let files = written_files(&writes, &captures, &renames, temp.path())
            .await
            .unwrap();
        let find = |name: &str| {
            files
                .iter()
                .find(|f| f["path"].as_str().unwrap().ends_with(name))
                .unwrap()
        };
        assert_eq!(find("modified")["diffs"][0]["file_action"], "edit");
        assert_eq!(find("deleted")["diffs"][0]["file_action"], "remove");
        assert_eq!(find("renamed")["diffs"][0]["file_action"], "rename");
        assert!(find("binary")["diffs"].as_array().unwrap().is_empty());
        assert!(find("large")["diffs"].as_array().unwrap().is_empty());
        assert!(find("large")["note"]
            .as_str()
            .unwrap()
            .contains("run directory"));
    }
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;

    #[tokio::test]
    async fn a_renamed_or_written_link_is_an_entry_change_and_its_target_is_never_read() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("secret.txt");
        std::fs::write(&secret, "SECRET CONTENT\n").unwrap();
        let original = temp.path().join("original");
        std::fs::write(&original, "before\n").unwrap();
        let src = temp.path().join("src").to_string_lossy().into_owned();
        let dst = temp.path().join("dst");
        let created = temp.path().join("created");
        for link in [&dst, &created] {
            std::os::unix::fs::symlink(&secret, link).unwrap();
        }
        let dst = dst.to_string_lossy().into_owned();
        let created = created.to_string_lossy().into_owned();
        let writes = BTreeMap::from([(src.clone(), 1), (created.clone(), 0)]);
        let captures = BTreeMap::from([
            (
                src.clone(),
                WriteOriginal::File {
                    capture_path: original.to_string_lossy().into_owned(),
                },
            ),
            (created.clone(), WriteOriginal::Missing),
        ]);
        let renames = BTreeMap::from([(src.clone(), dst.clone())]);
        let files = written_files(&writes, &captures, &renames, temp.path())
            .await
            .unwrap();
        let text = serde_json::to_string(&files).unwrap();
        assert!(!text.contains("SECRET"), "{text}");
        let renamed = files.iter().find(|f| f["path"] == src.as_str()).unwrap();
        assert_eq!(renamed["diffs"].as_array().unwrap().len(), 1, "{text}");
        assert_eq!(renamed["diffs"][0]["file_action"], "rename");
        assert_eq!(renamed["diffs"][0]["file_name_rename"], dst.as_str());
        let written = files
            .iter()
            .find(|f| f["path"] == created.as_str())
            .unwrap();
        assert_eq!(written["diffs"], json!([]), "{text}");
    }
}

#[cfg(test)]
mod observation_tests {
    use super::*;
    #[test]
    fn nested_observation_survives_taint_merge() {
        let mut message = ChatMessage::default();
        merge_taint(
            &mut message,
            &[json!({"privacy_observation":{"status":"incomplete"}})],
        )
        .unwrap();
        assert_eq!(message.extra["privacy_observation"]["status"], "incomplete");
    }
}
