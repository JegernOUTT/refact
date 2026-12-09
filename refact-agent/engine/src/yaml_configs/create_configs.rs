use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

use crate::global_context::GlobalContext;

const DEFAULT_CHECKSUM_FILE: &str = "default-checksums.yaml";
const PRIVACY_CONFIG: &str = "privacy.yaml";
/// The built-in `indexing.yaml`, written on first start and used as the indexing defaults.
pub const DEFAULT_INDEXING_YAML: &str = include_str!("default_indexing.yaml");

pub async fn yaml_configs_try_create_all(gcx: Arc<GlobalContext>) -> Result<String, String> {
    yaml_configs_for_startup(&gcx.config_dir, &gcx.cache_dir, &gcx.cmdline).await
}

pub async fn yaml_configs_for_startup(
    config_dir: &Path,
    cache_dir: &Path,
    cmdline: &crate::global_context::CommandLine,
) -> Result<String, String> {
    let explicit = (!cmdline.privacy_yaml.is_empty())
        .then(|| crate::files_correction::canonical_path(cmdline.privacy_yaml.clone()));
    yaml_configs_in_dir(config_dir, cache_dir, explicit.as_deref()).await
}

async fn yaml_configs_in_dir(
    config_dir: &Path,
    cache_dir: &Path,
    explicit: Option<&Path>,
) -> Result<String, String> {
    let default_path = config_dir.join(PRIVACY_CONFIG);
    let legacy_path = cache_dir.join(PRIVACY_CONFIG);
    let privacy_path = match explicit {
        Some(path) => {
            if let Err(error) = ensure_privacy_config(&default_path, &legacy_path).await {
                tracing::warn!("{error}; validating the explicit privacy policy");
                let policy = refact_privacy::load_policy(path, &[], None).await;
                if let Some(error) = policy.error {
                    return Err(format!("cannot use the explicit privacy policy: {error}"));
                }
            }
            path
        }
        None => {
            ensure_privacy_config(&default_path, &legacy_path).await?;
            &default_path
        }
    };

    let dirs_to_create = [
        config_dir.join("integrations.d"),
        config_dir.join("providers.d"),
    ];
    for dir in dirs_to_create {
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!("Failed to create directory {:?}: {}", dir, e);
        }
    }

    let files = [
        ("indexing.yaml", DEFAULT_INDEXING_YAML),
        (
            "builtin_tools.yaml",
            include_str!("default_builtin_tools.yaml"),
        ),
    ];

    for (file_name, content) in files {
        let file_path = config_dir.join(file_name);

        if let Err(e) = _yaml_file_exists_or_create(config_dir, &file_path, content).await {
            tracing::warn!("Error processing {:?}: {}", file_path, e);
        }
    }

    Ok(privacy_path.to_string_lossy().into_owned())
}

async fn ensure_privacy_config(config_path: &Path, legacy_path: &Path) -> Result<(), String> {
    let config_path = config_path.to_path_buf();
    let legacy_path = legacy_path.to_path_buf();
    tokio::task::spawn_blocking(move || initialize_privacy_config(&config_path, &legacy_path))
        .await
        .map_err(|error| format!("privacy config initialization task failed: {error}"))?
}

fn initialize_privacy_config(config_path: &Path, legacy_path: &Path) -> Result<(), String> {
    if path_entry_exists(config_path)? {
        return Ok(());
    }
    if path_entry_exists(legacy_path)? {
        if path_entry_exists(config_path)? {
            return Ok(());
        }
        return Err(format!(
            "legacy privacy policy {} was not migrated; move it to {} before starting Refact",
            legacy_path.display(),
            config_path.display()
        ));
    }

    let published = publish_private_privacy(config_path, |file| {
        file.write_all(include_bytes!("default_privacy.yaml"))
    })
    .map_err(|error| format!("failed to publish {}: {error}", config_path.display()))?;
    if published {
        tracing::info!("created {}", config_path.display());
    }
    Ok(())
}

pub(crate) fn publish_private_privacy(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<bool> {
    let parent = path.parent().expect("privacy config must have a parent");
    let mut file = tempfile::Builder::new()
        .prefix(".refact-privacy-")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    write(file.as_file_mut())?;
    file.as_file().sync_all()?;
    let published = publish_privacy_config(file, path)?;
    if published {
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(published)
}

fn path_entry_exists(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("failed to inspect {}: {error}", path.display())),
    }
}

fn publish_privacy_config(file: tempfile::NamedTempFile, path: &Path) -> io::Result<bool> {
    match file.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error),
    }
}

async fn _yaml_file_exists_or_create(
    config_dir: &Path,
    config_path: &Path,
    the_default: &str,
) -> Result<(), String> {
    let config_name = config_path
        .file_name()
        .ok_or_else(|| format!("{} is not a file", config_path.display()))?
        .to_string_lossy()
        .to_string();

    let checksums_dict = read_checksums(config_dir).await?;

    if config_path.exists() {
        let existing_content = tokio::fs::read_to_string(config_path)
            .await
            .map_err(|e| format!("failed to read {}: {}", config_name, e))?;
        if existing_content == the_default {
            // normal exit, content == default
            return Ok(());
        }
        let existing_checksum = calculate_checksum(&existing_content);
        if existing_checksum
            == checksums_dict
                .get(&config_name)
                .map(|s| s.as_str())
                .unwrap_or("")
        {
            tracing::info!("\n * * * detected that {} is a default config from a previous version of this binary, no changes made by human, overwrite * * *\n", config_path.display());
        } else {
            // normal exit, config changed by user
            return Ok(());
        }
    }

    let mut f = File::create(config_path)
        .await
        .map_err(|e| format!("failed to create {}: {}", config_name, e))?;
    f.write_all(the_default.as_bytes())
        .await
        .map_err(|e| format!("failed to write into {}: {}", config_name, e))?;
    tracing::info!("created {}", config_path.display());

    let new_checksum = calculate_checksum(the_default);
    update_checksum(config_dir, config_name, &new_checksum).await?;

    Ok(())
}

fn calculate_checksum(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    format!("{:x}", hasher.finalize())
}

async fn read_checksums(config_dir: &Path) -> Result<HashMap<String, String>, String> {
    let checksum_path = config_dir.join(DEFAULT_CHECKSUM_FILE);
    if checksum_path.exists() {
        let content = tokio::fs::read_to_string(&checksum_path)
            .await
            .map_err(|e| format!("failed to read {}: {}", DEFAULT_CHECKSUM_FILE, e))?;
        let checksums: HashMap<String, String> = serde_yaml::from_str(&content)
            .map_err(|e| format!("failed to parse {}: {}", DEFAULT_CHECKSUM_FILE, e))?;
        Ok(checksums)
    } else {
        Ok(HashMap::new())
    }
}

async fn update_checksum(
    config_dir: &Path,
    config_name: String,
    checksum: &str,
) -> Result<(), String> {
    let checksum_path = config_dir.join(DEFAULT_CHECKSUM_FILE);
    let mut checksums = read_checksums(config_dir).await?;
    checksums.insert(config_name, checksum.to_string());
    let content = format!(
        "# This file allows to determine whether a config file still has the default text, so we can upgrade it.\n#\n{}",
        serde_yaml::to_string(&checksums).unwrap()
    );
    tokio::fs::write(&checksum_path, content)
        .await
        .map_err(|e| format!("failed to write {}: {}", DEFAULT_CHECKSUM_FILE, e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fresh_config_has_no_optional_privacy_restrictions() {
        let config = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = config.path().join("privacy.yaml");
        assert_eq!(
            yaml_configs_in_dir(config.path(), cache.path(), None)
                .await
                .unwrap(),
            path.to_string_lossy()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = refact_privacy::load_policy(&path, &[], None).await;
        assert_eq!(loaded.error, None);
        assert_eq!(loaded.policy.blocked, ["secrets.yaml"]);
        assert_eq!(loaded.policy.zones.len(), 1);
        assert_eq!(loaded.policy.zones[0].name, "normal");
        assert_eq!(loaded.policy.zones[0].patterns, ["*"]);
        assert_eq!(loaded.policy.zones[0].send_to, ["*"]);
        assert!(loaded.policy.tool_access.providers.is_empty());
    }

    #[tokio::test]
    async fn config_creation_preserves_existing_privacy_bytes() {
        let cache = tempfile::tempdir().unwrap();
        let old_stock = "privacy_rules:\n  blocked: ['secrets.yaml', '*.pem']\n";
        let custom = "# My rule\nprivacy_rules:\n  blocked: ['private/**']\n";
        let invalid = "privacy_rules: [\n";
        for (content, expected_blocks) in [
            (old_stock, Some(&["secrets.yaml", "*.pem"][..])),
            (custom, Some(&["private/**"][..])),
            (invalid, None),
        ] {
            let config = tempfile::tempdir().unwrap();
            let path = config.path().join("privacy.yaml");
            tokio::fs::write(&path, content).await.unwrap();
            update_checksum(
                config.path(),
                "privacy.yaml".into(),
                &calculate_checksum(old_stock),
            )
            .await
            .unwrap();

            assert_eq!(
                yaml_configs_in_dir(config.path(), cache.path(), None)
                    .await
                    .unwrap(),
                path.to_string_lossy()
            );
            assert_eq!(tokio::fs::read(&path).await.unwrap(), content.as_bytes());
            let loaded = refact_privacy::load_policy(&path, &[], None).await;
            match expected_blocks {
                Some(blocked) => {
                    assert_eq!(loaded.error, None);
                    assert_eq!(loaded.policy.blocked.as_slice(), blocked);
                }
                None => assert!(loaded.error.is_some()),
            }
        }
    }

    #[tokio::test]
    async fn unmigrated_legacy_privacy_prevents_fresh_defaults() {
        let config = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let legacy_path = cache.path().join(PRIVACY_CONFIG);
        let legacy_policy = b"privacy_rules:\n  blocked: ['*.private']\n";
        std::fs::write(&legacy_path, legacy_policy).unwrap();

        // The paths here represent the result of a failed migration, including EXDEV.
        let error = yaml_configs_in_dir(config.path(), cache.path(), None)
            .await
            .unwrap_err();
        assert!(error.contains("was not migrated"), "{error}");
        assert!(error.contains(legacy_path.to_str().unwrap()), "{error}");
        assert!(!config.path().join(PRIVACY_CONFIG).exists());
        assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_policy);

        let explicit = config.path().join("explicit.yaml");
        let error = yaml_configs_in_dir(config.path(), cache.path(), Some(&explicit))
            .await
            .unwrap_err();
        assert!(
            error.contains("cannot use the explicit privacy policy"),
            "{error}"
        );
        let explicit_policy = b"privacy_rules:\n  blocked: ['*.company']\n";
        std::fs::write(&explicit, explicit_policy).unwrap();
        assert_eq!(
            yaml_configs_in_dir(config.path(), cache.path(), Some(&explicit))
                .await
                .unwrap(),
            explicit.to_string_lossy()
        );
        let loaded = refact_privacy::load_policy(&explicit, &[], None).await;
        assert_eq!(loaded.error, None);
        assert_eq!(loaded.policy.blocked, ["*.company"]);

        let stock = config.path().join(PRIVACY_CONFIG);
        let error = yaml_configs_in_dir(config.path(), cache.path(), Some(&stock))
            .await
            .unwrap_err();
        assert!(
            error.contains("cannot use the explicit privacy policy"),
            "{error}"
        );
        assert!(!config.path().join(PRIVACY_CONFIG).exists());
        assert_eq!(std::fs::read(&legacy_path).unwrap(), legacy_policy);
    }

    #[tokio::test]
    async fn explicit_stock_privacy_path_is_initialized_on_a_fresh_profile() {
        let config = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let stock = config.path().join(PRIVACY_CONFIG);
        let returned = yaml_configs_in_dir(config.path(), cache.path(), Some(&stock))
            .await
            .unwrap();
        assert_eq!(returned, stock.to_string_lossy());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::metadata(&stock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = refact_privacy::load_policy(Path::new(&returned), &[], None).await;
        assert_eq!(loaded.error, None);
        assert_eq!(loaded.policy.blocked, ["secrets.yaml"]);
    }

    #[tokio::test]
    async fn distinct_explicit_privacy_still_creates_the_stock_default() {
        let config = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let explicit = config.path().join("explicit.yaml");
        std::fs::write(&explicit, b"privacy_rules:\n  blocked: ['*.company']\n").unwrap();
        assert_eq!(
            yaml_configs_in_dir(config.path(), cache.path(), Some(&explicit))
                .await
                .unwrap(),
            explicit.to_string_lossy()
        );
        assert_eq!(
            std::fs::read(config.path().join(PRIVACY_CONFIG)).unwrap(),
            include_bytes!("default_privacy.yaml")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_privacy_is_validated_when_unselected_paths_are_uninspectable() {
        use std::os::unix::fs::PermissionsExt;

        struct Searchable<'a>(&'a Path);
        impl Drop for Searchable<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
            }
        }

        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let cache = root.path().join("cache");
        let not_a_dir = root.path().join("not-a-dir");
        std::fs::create_dir(&config).unwrap();
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(
            cache.join(PRIVACY_CONFIG),
            b"privacy_rules:\n  blocked: ['*.private']\n",
        )
        .unwrap();
        std::fs::write(&not_a_dir, b"").unwrap();
        let valid = root.path().join("valid.yaml");
        std::fs::write(&valid, b"privacy_rules:\n  blocked: ['*.company']\n").unwrap();
        let invalid = root.path().join("invalid.yaml");
        std::fs::write(&invalid, b"privacy_rules: [\n").unwrap();
        let missing = root.path().join("missing.yaml");

        let _searchable = Searchable(&cache);
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o000)).unwrap();
        for (config_dir, cache_dir) in [
            (&config, &cache),
            (&config, &not_a_dir),
            (&not_a_dir, &cache),
        ] {
            let without_override = yaml_configs_in_dir(config_dir, cache_dir, None).await;
            assert!(without_override.is_err(), "{without_override:?}");
            for explicit in [&invalid, &missing] {
                let error = yaml_configs_in_dir(config_dir, cache_dir, Some(explicit))
                    .await
                    .unwrap_err();
                assert!(
                    error.contains("cannot use the explicit privacy policy"),
                    "{error}"
                );
            }
            assert_eq!(
                yaml_configs_in_dir(config_dir, cache_dir, Some(&valid))
                    .await
                    .unwrap(),
                valid.to_string_lossy()
            );
        }
        assert!(!config.join(PRIVACY_CONFIG).exists());
    }

    #[test]
    fn publish_keeps_privacy_that_appeared_after_staging() {
        let config = tempfile::tempdir().unwrap();
        let path = config.path().join(PRIVACY_CONFIG);
        let mut staged = tempfile::NamedTempFile::new_in(config.path()).unwrap();
        staged
            .write_all(include_bytes!("default_privacy.yaml"))
            .unwrap();
        staged.as_file().sync_all().unwrap();
        assert!(!path.exists());
        let existing = b"privacy_rules: [malformed\n";
        std::fs::write(&path, existing).unwrap();

        let staged_path = staged.path().to_owned();
        assert!(!publish_privacy_config(staged, &path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), existing);
        assert!(!staged_path.exists());
    }
}
