//! Credentials for native MCP OAuth live under a trusted host root, never in project YAML.
//! Unix checks owner and private mode bits; inherited extended ACLs are not audited.
//! Windows relies on the trusted per-user host root's inherited ACLs. The caller must
//! supply a root and ancestors that untrusted principals cannot modify.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufReader, ErrorKind};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

use sha2::{Digest, Sha256};

use super::mcp_auth::MCPOAuthTokens;

const STORE_DIR: &str = "mcp_oauth_tokens";

pub(super) async fn load(
    host_root: &Path,
    config_path: &Path,
) -> io::Result<Option<MCPOAuthTokens>> {
    let path = entry_path(host_root, config_path)?;
    tokio::task::spawn_blocking(move || load_entry(&path))
        .await
        .map_err(|_| io::Error::other("MCP OAuth token load task failed"))?
}

pub(super) async fn save(
    host_root: &Path,
    config_path: &Path,
    tokens: &MCPOAuthTokens,
) -> io::Result<()> {
    let path = entry_path(host_root, config_path)?;
    let tokens = tokens.clone();
    tokio::task::spawn_blocking(move || save_entry(&path, &tokens))
        .await
        .map_err(|_| io::Error::other("MCP OAuth token save task failed"))?
}

pub(super) async fn clear(host_root: &Path, config_path: &Path) -> io::Result<()> {
    let path = entry_path(host_root, config_path)?;
    tokio::task::spawn_blocking(move || clear_entry(&path))
        .await
        .map_err(|_| io::Error::other("MCP OAuth token clear task failed"))?
}

fn entry_path(host_root: &Path, config_path: &Path) -> io::Result<PathBuf> {
    if !cfg!(any(unix, windows)) {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "private MCP OAuth token storage is not supported on this platform",
        ));
    }
    if !host_root.is_absolute() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "MCP OAuth token store requires an absolute host root",
        ));
    }
    // The caller must canonicalize the integration path. It is only a key here;
    // the store never opens the YAML, including when clearing a removed config.
    if !config_path.is_absolute()
        || config_path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "MCP OAuth token store requires an absolute canonical integration path",
        ));
    }
    let key = hex::encode(Sha256::digest(config_path.as_os_str().as_encoded_bytes()));
    Ok(host_root.join(STORE_DIR).join(format!("{key}.json")))
}

fn load_entry(path: &Path) -> io::Result<Option<MCPOAuthTokens>> {
    if !check_store_dir(store_dir(path))? || !check_existing_entry(path)? {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_context("open token entry", error)),
    };
    check_file(&file)?;
    serde_json::from_reader(BufReader::new(file))
        .map(Some)
        .map_err(|error| {
            // Serde's display text can include offending values, including tokens.
            let kind = error.io_error_kind().unwrap_or(ErrorKind::InvalidData);
            io::Error::new(
                kind,
                format!(
                    "MCP OAuth token entry could not be read ({:?}, line {}, column {})",
                    error.classify(),
                    error.line(),
                    error.column()
                ),
            )
        })
}

fn save_entry(path: &Path, tokens: &MCPOAuthTokens) -> io::Result<()> {
    let dir = store_dir(path);
    if !check_store_dir(dir)? {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => (),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => (),
            Err(error) => return Err(io_context("create token store directory", error)),
        }
        if !check_store_dir(dir)? {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "MCP OAuth token store disappeared",
            ));
        }
    }
    check_existing_entry(path)?;
    let mut staged =
        private_tempfile(dir).map_err(|error| io_context("create temporary token entry", error))?;
    check_file(staged.as_file())?;
    serde_json::to_writer(staged.as_file_mut(), tokens).map_err(|error| {
        io::Error::new(
            error.io_error_kind().unwrap_or(ErrorKind::InvalidData),
            "MCP OAuth token entry could not be written",
        )
    })?;
    staged
        .as_file()
        .sync_all()
        .map_err(|error| io_context("sync token entry", error))?;
    // A same-directory rename publishes the whole record at once. It replaces
    // the final directory entry, not the target of a symlink at that name.
    staged
        .persist(path)
        .map_err(|error| io_context("replace token entry", error.error))?;
    Ok(())
}

fn private_tempfile(dir: &Path) -> io::Result<tempfile::NamedTempFile> {
    #[cfg(unix)]
    {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(dir)
    }
    #[cfg(not(unix))]
    tempfile::NamedTempFile::new_in(dir)
}

fn clear_entry(path: &Path) -> io::Result<()> {
    if !check_store_dir(store_dir(path))? || !check_existing_entry(path)? {
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_context("remove token entry", error)),
    }
}

fn store_dir(path: &Path) -> &Path {
    path.parent()
        .expect("generated token entry always has a store directory")
}

fn check_store_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            check_private(&metadata, true)?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_context("inspect token store directory", error)),
    }
}

fn check_existing_entry(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            check_private(&metadata, false)?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_context("inspect token entry", error)),
    }
}

fn check_file(file: &File) -> io::Result<()> {
    let metadata = file
        .metadata()
        .map_err(|error| io_context("inspect open token entry", error))?;
    check_private(&metadata, false)
}

fn check_private(metadata: &Metadata, directory: bool) -> io::Result<()> {
    let expected_type = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !expected_type || metadata.file_type().is_symlink() {
        return Err(insecure_entry(directory));
    }
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || (!directory && metadata.nlink() != 1)
    {
        return Err(insecure_entry(directory));
    }
    #[cfg(windows)]
    if metadata.file_attributes() & 0x0400 != 0 {
        // FILE_ATTRIBUTE_REPARSE_POINT
        return Err(insecure_entry(directory));
    }
    Ok(())
}

fn insecure_entry(directory: bool) -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        if directory {
            "MCP OAuth token store directory must be private and cannot be a link"
        } else {
            "MCP OAuth token entry must be a private regular file and cannot be a link"
        },
    )
}

fn io_context(action: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("MCP OAuth token store: {action}: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = "auth_type: oauth2_pkce\n";
    const ACCESS: &str = "fake-oauth-access-value";
    const REFRESH: &str = "fake-oauth-refresh-value";
    const SECRET: &str = "fake-oauth-client-secret";

    fn integration_config(workspace: &Path, name: &str) -> PathBuf {
        let path = workspace.join(name);
        fs::write(&path, YAML).unwrap();
        path.canonicalize().unwrap()
    }

    fn fake_tokens() -> MCPOAuthTokens {
        MCPOAuthTokens {
            access_token: ACCESS.into(),
            refresh_token: REFRESH.into(),
            client_secret: Some(SECRET.into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn round_trip_overwrite_and_logout_do_not_modify_yaml() {
        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let config = integration_config(workspace.path(), "mcp.yaml");
        assert_eq!(load(root.path(), &config).await.unwrap(), None);
        clear(root.path(), &config).await.unwrap();
        assert!(!root.path().join(STORE_DIR).exists());

        let original = fake_tokens();
        save(root.path(), &config, &original).await.unwrap();
        let entry = entry_path(root.path(), &config).unwrap();
        assert!(entry.is_file());
        assert_eq!(load(root.path(), &config).await.unwrap(), Some(original));
        assert_eq!(fs::read_to_string(&config).unwrap(), YAML);

        let replacement = MCPOAuthTokens {
            access_token: "fake-updated-access".into(),
            expires_at: 123456,
            ..Default::default()
        };
        save(root.path(), &config, &replacement).await.unwrap();
        assert_eq!(load(root.path(), &config).await.unwrap(), Some(replacement));
        assert_eq!(fs::read_dir(entry.parent().unwrap()).unwrap().count(), 1);
        assert_eq!(fs::read_to_string(&config).unwrap(), YAML);

        clear(root.path(), &config).await.unwrap();
        clear(root.path(), &config).await.unwrap();
        assert_eq!(load(root.path(), &config).await.unwrap(), None);
        assert!(!entry.exists());
        assert_eq!(fs::read_to_string(&config).unwrap(), YAML);
    }

    #[tokio::test]
    async fn different_canonical_paths_with_the_same_basename_are_isolated() {
        let root = tempfile::tempdir().unwrap();
        let workspace_a = tempfile::tempdir().unwrap();
        let workspace_b = tempfile::tempdir().unwrap();
        let config_a = integration_config(workspace_a.path(), "mcp.yaml");
        let config_b = integration_config(workspace_b.path(), "mcp.yaml");
        let tokens_a = fake_tokens();
        let tokens_b = MCPOAuthTokens {
            access_token: "second-fake-access".into(),
            ..Default::default()
        };
        save(root.path(), &config_a, &tokens_a).await.unwrap();
        assert_eq!(load(root.path(), &config_b).await.unwrap(), None);
        save(root.path(), &config_b, &tokens_b).await.unwrap();
        assert_eq!(load(root.path(), &config_a).await.unwrap(), Some(tokens_a));
        clear(root.path(), &config_a).await.unwrap();
        assert_eq!(load(root.path(), &config_b).await.unwrap(), Some(tokens_b));
    }

    #[tokio::test]
    async fn malformed_entries_report_errors_without_quoting_payload() {
        let root = tempfile::tempdir().unwrap();
        let config = integration_config(root.path(), "mcp.yaml");
        save(root.path(), &config, &fake_tokens()).await.unwrap();
        let entry = entry_path(root.path(), &config).unwrap();
        fs::write(entry, format!(r#"{{"expires_at":"{SECRET}"}}"#)).unwrap();
        let error = load(root.path(), &config).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(!error.to_string().contains(SECRET));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn private_mode_is_enforced_for_directory_and_entry() {
        let root = tempfile::tempdir().unwrap();
        let config = integration_config(root.path(), "mcp.yaml");
        let tokens = fake_tokens();
        save(root.path(), &config, &tokens).await.unwrap();
        let entry = entry_path(root.path(), &config).unwrap();
        let dir = entry.parent().unwrap();
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o077, 0);
        assert_eq!(fs::metadata(&entry).unwrap().mode() & 0o077, 0);

        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_denied(root.path(), &config, &tokens).await;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&entry, fs::Permissions::from_mode(0o644)).unwrap();
        assert_denied(root.path(), &config, &tokens).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn redirected_entries_are_neither_followed_nor_modified() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let config = integration_config(workspace.path(), "mcp.yaml");
        let tokens = fake_tokens();
        let entry = entry_path(root.path(), &config).unwrap();
        let dir = entry.parent().unwrap();

        symlink(workspace.path(), dir).unwrap();
        assert_denied(root.path(), &config, &tokens).await;
        assert_eq!(fs::read_dir(workspace.path()).unwrap().count(), 1);
        fs::remove_file(dir).unwrap();

        save(root.path(), &config, &tokens).await.unwrap();
        let target = workspace.path().join("sentinel");
        fs::rename(&entry, &target).unwrap();
        symlink(&target, &entry).unwrap();
        assert_denied(root.path(), &config, &tokens).await;
        assert_eq!(fs::read_link(&entry).unwrap(), target);
        fs::remove_file(&entry).unwrap();

        fs::hard_link(&target, &entry).unwrap();
        assert_denied(root.path(), &config, &tokens).await;
        assert_eq!(
            serde_json::from_slice::<MCPOAuthTokens>(&fs::read(target).unwrap()).unwrap(),
            tokens
        );
    }

    #[cfg(unix)]
    async fn assert_denied(host_root: &Path, config: &Path, tokens: &MCPOAuthTokens) {
        assert_eq!(
            load(host_root, config).await.unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            save(host_root, config, tokens).await.unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            clear(host_root, config).await.unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }
}
