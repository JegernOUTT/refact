use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::json;

use super::{print_json, write_error, CliError, DaemonInfo, DaemonStatus, UNINSTALL_MANUAL};

const INSTALL_BIN: &str = ".refact/bin/refact";
const BEGIN: &[u8] = b"# >>> Refact installer >>>";
const END: &[u8] = b"# <<< Refact installer <<<";
const POSIX_PATH: &[u8] = b"export PATH=\"$HOME/.refact/bin:$PATH\"";
const FISH_PATH: &[u8] = b"fish_add_path \"$HOME/.refact/bin\"";
const MAX_INPUT: u64 = 1024 * 1024;
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const PRESERVED: &str = "Configuration, cache, credentials, and project data are preserved.";

#[cfg(test)]
mod tests;

pub(super) async fn run(
    apply: bool,
    json_output: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| unsupported("HOME is not set"))?;
    let expected = home.join(INSTALL_BIN);
    let exe = Path::new("/proc/self/exe");
    if fs::read_link(exe).ok().as_deref() != Some(expected.as_path()) {
        return Err(unsupported(
            "the running executable is not at $HOME/.refact/bin/refact",
        ));
    }
    let running = fs::metadata(exe)
        .map_err(|e| unsupported(format!("cannot identify the running executable: {e}")))?;
    let uid = unsafe { libc::geteuid() };
    if uid != unsafe { libc::getuid() } {
        return Err(unsupported(
            "uninstall must run without elevated privileges",
        ));
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let setup = Install {
        home,
        xdg,
        uid,
        running: identity(&running),
    };
    let plan = setup.plan()?;
    let stopped = if apply {
        let daemon_dir = setup.home.join(".cache/refact/daemon");
        if crate::daemon::paths::daemon_dir() != daemon_dir {
            return Err(shutdown_error(
                "a non-default daemon directory is configured",
            ));
        }
        let (stopped, fence) =
            stop_install_daemon(&daemon_dir, &plan.binary.path, setup.running, uid).await?;
        setup.apply_checked(&plan, || {
            fence
                .recheck(&daemon_dir, uid)
                .map_err(|reason| shutdown_error(&reason))
        })?;
        Some(stopped)
    } else {
        None
    };
    plan.report(stopped, json_output, out)?;
    Ok(0)
}

fn unsupported(reason: impl std::fmt::Display) -> CliError {
    CliError::runtime(format!(
        "Cannot identify a supported Linux standalone installation: {reason}. {UNINSTALL_MANUAL}"
    ))
}

fn shutdown_error(reason: &str) -> CliError {
    CliError::runtime(format!("Uninstall refused: {reason}. No installation files were changed. Stop the correct daemon manually before retrying; use its IDE or package manager if applicable."))
}

type Identity = (u64, u64);

fn identity(metadata: &Metadata) -> Identity {
    (metadata.dev(), metadata.ino())
}

#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    id: Identity,
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<Metadata> for Snapshot {
    fn from(m: Metadata) -> Self {
        Self {
            id: identity(&m),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            links: m.nlink(),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

struct Install {
    home: PathBuf,
    xdg: Option<PathBuf>,
    uid: u32,
    running: Identity,
}

#[derive(PartialEq, Eq)]
struct Target {
    path: PathBuf,
    parent_id: Identity,
    snapshot: Snapshot,
}

impl Target {
    fn new(path: &Path, dir: &File, metadata: Metadata) -> io::Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            parent_id: identity(&dir.metadata()?),
            snapshot: metadata.into(),
        })
    }

    fn checked_parent(&self, uid: u32) -> io::Result<File> {
        let dir = mutable_parent(&self.path, uid)?;
        self.check_at(&dir)?;
        Ok(dir)
    }

    fn check_at(&self, dir: &File) -> io::Result<()> {
        let entry = at(dir, name(&self.path));
        if identity(&dir.metadata()?) != self.parent_id
            || Snapshot::from(fs::symlink_metadata(entry)?) != self.snapshot
        {
            return Err(io::Error::other(
                "file or its parent changed since planning",
            ));
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
struct Profile {
    target: Target,
    before: Vec<u8>,
    after: Vec<u8>,
}

#[derive(PartialEq, Eq, Serialize)]
struct Warning {
    path: String,
    reason: String,
}

#[derive(PartialEq, Eq)]
struct Plan {
    binary: Target,
    links: Vec<Target>,
    profiles: Vec<Profile>,
    warnings: Vec<Warning>,
}

impl Install {
    fn plan(&self) -> Result<Plan, CliError> {
        let binary = self.binary().map_err(unsupported)?;
        let mut plan = Plan {
            binary,
            links: Vec::new(),
            profiles: Vec::new(),
            warnings: Vec::new(),
        };
        for path in [".local/bin/refact", "bin/refact"].map(|p| self.home.join(p)) {
            match self.link(&path, &plan.binary.path) {
                Ok(Some(link)) => plan.links.push(link),
                Ok(None) => {}
                Err(error) => plan.warn(&path, error),
            }
        }
        let fish_default = self.home.join(".config/fish/config.fish");
        let mut profiles = vec![
            (self.home.join(".bashrc"), POSIX_PATH),
            (self.home.join(".zshrc"), POSIX_PATH),
            (self.home.join(".profile"), POSIX_PATH),
            (fish_default.clone(), FISH_PATH),
        ];
        if let Some(xdg) = &self.xdg {
            let path = xdg.join("fish/config.fish");
            if path != fish_default {
                profiles.push((path, FISH_PATH));
            }
        }
        for (path, body) in profiles {
            match self.profile(&path, body) {
                Ok(Some(profile)) => plan.profiles.push(profile),
                Ok(None) => {}
                Err(error) => plan.warn(&path, error),
            }
        }
        Ok(plan)
    }

    fn binary(&self) -> io::Result<Target> {
        let path = self.home.join(INSTALL_BIN);
        let dir = mutable_parent(&path, self.uid)?;
        let meta = fs::symlink_metadata(at(&dir, name(&path)))?;
        if !owned_file(&meta, self.uid)
            || identity(&meta) != self.running
            || meta.mode() & 0o111 == 0
        {
            return Err(io::Error::other(
                "$HOME/.refact/bin/refact is not the running user's single-link executable",
            ));
        }
        Target::new(&path, &dir, meta)
    }

    fn link(&self, path: &Path, binary: &Path) -> io::Result<Option<Target>> {
        let Some(dir) = optional(mutable_parent(path, self.uid))? else {
            return Ok(None);
        };
        let entry = at(&dir, name(path));
        let Some(meta) = optional(fs::symlink_metadata(&entry))? else {
            return Ok(None);
        };
        if !meta.is_symlink()
            || meta.uid() != self.uid
            || meta.nlink() != 1
            || fs::read_link(&entry)?.as_os_str() != binary.as_os_str()
        {
            return Err(io::Error::other("not an exact installer symlink"));
        }
        Target::new(path, &dir, meta).map(Some)
    }

    fn profile(&self, path: &Path, body: &[u8]) -> io::Result<Option<Profile>> {
        let Some(dir) = optional(mutable_parent(path, self.uid))? else {
            return Ok(None);
        };
        let entry = at(&dir, name(path));
        let Some(meta) = optional(fs::symlink_metadata(&entry))? else {
            return Ok(None);
        };
        if !owned_file(&meta, self.uid) {
            return Err(io::Error::other(
                "not a single-link regular profile owned by the current user",
            ));
        }
        let target = Target::new(path, &dir, meta)?;
        let before = read_snapshot(&entry, &target.snapshot)?;
        let Some(after) = remove_block(&before, body)? else {
            return Ok(None);
        };
        Ok(Some(Profile {
            target,
            before,
            after,
        }))
    }

    fn apply_checked(
        &self,
        plan: &Plan,
        check: impl FnOnce() -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        if &self.plan()? != plan {
            return Err(CliError::runtime("Uninstall plan changed while checking the daemon. No installation files were changed; run the preview again."));
        }
        check()?;
        for profile in &plan.profiles {
            let target = &profile.target;
            mutate(target, || {
                let dir = target.checked_parent(self.uid)?;
                let entry = at(&dir, name(&target.path));
                if read_snapshot(&entry, &target.snapshot)? != profile.before {
                    return Err(io::Error::other("profile content changed since planning"));
                }
                let mut tmp = tempfile::NamedTempFile::new_in(fd_path(&dir))?;
                tmp.write_all(&profile.after)?;
                tmp.as_file()
                    .set_permissions(fs::Permissions::from_mode(target.snapshot.mode & 0o777))?;
                tmp.as_file().sync_all()?;
                target.checked_parent(self.uid)?;
                tmp.persist(entry).map_err(|error| error.error)?;
                Ok(())
            })?;
        }
        for target in plan.links.iter().chain(std::iter::once(&plan.binary)) {
            mutate(target, || {
                let dir = target.checked_parent(self.uid)?;
                fs::remove_file(at(&dir, name(&target.path)))
            })?;
        }
        Ok(())
    }
}

fn mutate(target: &Target, operation: impl FnOnce() -> io::Result<()>) -> Result<(), CliError> {
    operation().map_err(|error| CliError::runtime(format!("Uninstall stopped at {:?}: {error}. Earlier cleanup may have succeeded; retry with $HOME/.refact/bin/refact uninstall.", target.path)))
}

impl Plan {
    fn warn(&mut self, path: &Path, reason: io::Error) {
        self.warnings.push(Warning {
            path: path.to_string_lossy().into_owned(),
            reason: reason.to_string(),
        });
    }

    fn report(
        &self,
        stopped: Option<bool>,
        json_output: bool,
        out: &mut dyn Write,
    ) -> Result<(), CliError> {
        let applied = stopped.is_some();
        if json_output {
            return print_json(
                out,
                &json!({
                    "ok": true, "applied": applied, "daemon_stopped": stopped,
                    "binary": self.binary.path.to_string_lossy(),
                    "links": self.links.iter().map(|link| link.path.to_string_lossy()).collect::<Vec<_>>(),
                    "profiles": self.profiles.iter().map(|p| p.target.path.to_string_lossy()).collect::<Vec<_>>(),
                    "warnings": self.warnings, "preserved": PRESERVED,
                }),
            );
        }
        if let Some(stopped) = stopped {
            writeln!(
                out,
                "{}",
                if stopped {
                    "Local daemon stopped."
                } else {
                    "No local daemon running."
                }
            )
            .map_err(write_error)?;
        } else {
            writeln!(out, "Uninstall preview (no files changed; daemon not contacted).\nRun `refact uninstall --apply` to stop the matching local daemon if running and apply:").map_err(write_error)?;
        }
        let verb = if applied { "Removed" } else { "Remove" };
        writeln!(out, "{verb} binary {:?}", self.binary.path).map_err(write_error)?;
        for link in &self.links {
            writeln!(out, "{verb} symlink {:?}", link.path).map_err(write_error)?;
        }
        for profile in &self.profiles {
            writeln!(
                out,
                "{verb} installer PATH block in {:?}",
                profile.target.path
            )
            .map_err(write_error)?;
        }
        for warning in &self.warnings {
            writeln!(
                out,
                "Warning: left {:?} unchanged ({}); review manually.",
                warning.path, warning.reason
            )
            .map_err(write_error)?;
        }
        writeln!(out, "{PRESERVED}").map_err(write_error)
    }
}

fn remove_block(bytes: &[u8], body: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let mut offset = 0;
    let mut markers = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let text = line.trim_ascii();
        if text == BEGIN || text == END {
            markers.push(offset);
        }
        offset += line.len();
    }
    if markers.is_empty() {
        return Ok(None);
    }
    let block = [BEGIN, b"\n", body, b"\n", END, b"\n"].concat();
    if markers.len() != 2 || !bytes[markers[0]..].starts_with(&block) {
        return Err(io::Error::other(
            "installer PATH markers are ambiguous or their block was changed",
        ));
    }
    let start = markers[0];
    Ok(Some(
        [&bytes[..start], &bytes[start + block.len()..]].concat(),
    ))
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn owned_file(meta: &Metadata, uid: u32) -> bool {
    meta.is_file() && meta.uid() == uid && meta.nlink() == 1
}

fn fd_path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn at(dir: &File, component: &OsStr) -> PathBuf {
    fd_path(dir).join(component)
}

fn name(path: &Path) -> &OsStr {
    path.file_name()
        .expect("uninstall only addresses named entries")
}

fn open_dir(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn real_dir(path: &Path, uid: u32) -> io::Result<File> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(io::Error::other(
            "requires a real absolute directory without parent traversal",
        ));
    }
    let mut dir = open_dir(Path::new("/"))?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            dir = open_dir(&at(&dir, name))?;
        }
    }
    owned_dir(dir, uid)
}

fn owned_dir(dir: File, uid: u32) -> io::Result<File> {
    let meta = dir.metadata()?;
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "directory is not owned exclusively by the current user",
        ));
    }
    Ok(dir)
}

fn mutable_parent(path: &Path, uid: u32) -> io::Result<File> {
    real_dir(path.parent().expect("uninstall paths have a parent"), uid)
}

fn open_read(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn read_snapshot(entry: &Path, snapshot: &Snapshot) -> io::Result<Vec<u8>> {
    let file = open_read(entry)?;
    if Snapshot::from(file.metadata()?) != *snapshot {
        return Err(io::Error::other("file changed during inspection"));
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_INPUT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INPUT || Snapshot::from(file.metadata()?) != *snapshot {
        return Err(io::Error::other(
            "file exceeded the inspection limit or changed during inspection",
        ));
    }
    Ok(bytes)
}

#[derive(Debug)]
struct DaemonFence {
    directory: Identity,
    lock: File,
    stale: Option<DaemonInfo>,
}

impl DaemonFence {
    /// Takes the daemon lease without waiting. Only a taken lease becomes a fence, which owns it
    /// and releases it when dropped; while another process holds the lease, the lock file comes
    /// back unchanged.
    fn try_take(directory: Identity, lock: File) -> Result<Result<Self, File>, String> {
        Ok(if try_daemon_lock(&lock)? {
            Ok(Self {
                directory,
                lock,
                stale: None,
            })
        } else {
            Err(lock)
        })
    }

    fn recheck(&self, path: &Path, uid: u32) -> Result<(), String> {
        let changed = "daemon directory, lock or metadata changed; retry after it settles";
        let dir = real_dir(path, uid).map_err(|_| changed)?;
        if self.directory != identity(&dir.metadata().map_err(|_| changed)?) {
            return Err(changed.into());
        }
        check_lock_path(&dir, &self.lock, uid)?;
        if daemon_info_at(&dir, uid)? != self.stale {
            return Err(changed.into());
        }
        Ok(())
    }
}

impl Drop for DaemonFence {
    /// Releases the lease explicitly. `flock` belongs to the open file description, and a child
    /// that another thread forks shares it until its exec closes the close-on-exec descriptor, so
    /// closing only this descriptor could keep the daemon lease after the fence is gone.
    fn drop(&mut self) {
        if let Err(error) = self.lock.unlock() {
            tracing::warn!("failed to release the daemon lease after uninstall: {error}");
        }
    }
}

fn check_lock_path(dir: &File, lock: &File, uid: u32) -> Result<(), String> {
    let changed = "daemon.lock changed during uninstall";
    let meta = fs::symlink_metadata(at(dir, OsStr::new("daemon.lock"))).map_err(|_| changed)?;
    if owned_file(&meta, uid) && identity(&meta) == identity(&lock.metadata().map_err(|_| changed)?)
    {
        Ok(())
    } else {
        Err(changed.into())
    }
}

fn daemon_dir_for_apply(path: &Path, uid: u32) -> io::Result<File> {
    let home = path
        .ancestors()
        .nth(3)
        .filter(|home| home.join(".cache/refact/daemon") == path)
        .ok_or_else(|| io::Error::other("invalid daemon directory"))?;
    let mut dir = real_dir(home, uid)?;
    for part in [".cache", "refact", "daemon"] {
        let entry = at(&dir, OsStr::new(part));
        dir = match open_dir(&entry) {
            Ok(dir) => owned_dir(dir, uid)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::DirBuilder::new().mode(0o700).create(&entry) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                owned_dir(open_dir(&entry)?, uid)?
            }
            Err(error) => return Err(error),
        };
    }
    Ok(dir)
}

fn open_daemon_lock(dir: &File, uid: u32) -> Result<File, String> {
    let path = at(dir, OsStr::new("daemon.lock"));
    let inspect = || -> Result<File, String> {
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("cannot inspect daemon.lock: {e}"))?;
        if !owned_file(&meta, uid) {
            return Err("daemon.lock is not a single-link file owned by the current user".into());
        }
        open_read(&path).map_err(|e| format!("cannot open daemon.lock: {e}"))
    };
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(lock) => Ok(lock),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => inspect(),
        Err(error) => Err(format!("cannot create daemon.lock: {error}")),
    }
}

async fn stop_install_daemon(
    path: &Path,
    binary: &Path,
    running: Identity,
    uid: u32,
) -> Result<(bool, DaemonFence), CliError> {
    stop_local(path, binary, running, uid)
        .await
        .map_err(|reason| shutdown_error(&reason))
}

async fn stop_local(
    path: &Path,
    binary: &Path,
    running: Identity,
    uid: u32,
) -> Result<(bool, DaemonFence), String> {
    let dir = daemon_dir_for_apply(path, uid)
        .map_err(|e| format!("cannot safely access the daemon directory: {e}"))?;
    let directory = identity(
        &dir.metadata()
            .map_err(|_| "cannot inspect daemon directory")?,
    );
    let lock = open_daemon_lock(&dir, uid)?;
    check_lock_path(&dir, &lock, uid)?;
    let lock = match DaemonFence::try_take(directory, lock)? {
        Ok(mut fence) => {
            let Some(info) = daemon_info_at(&dir, uid)? else {
                return Ok((false, fence));
            };
            if !pid_exists(info.pid)? {
                fence.stale = Some(info);
                return Ok((false, fence));
            }
            return Err("daemon.json has a live PID without a matching daemon lease".into());
        }
        Err(lock) => lock,
    };
    let Some(info) = daemon_info_at(&dir, uid)? else {
        return Err("daemon.lock is held but daemon.json is missing".into());
    };
    verify_daemon(&info, binary, running)?;
    let process = daemon_pidfd(info.pid)?;
    verify_lock_owner(&lock, info.pid)?;
    let status = verified_status(daemon_socket(&info)?, &info).await?;
    if (
        status.pid,
        status.port,
        status.started_at_ms,
        &status.version,
    ) != (info.pid, info.port, info.started_at_ms, &info.version)
        || daemon_info_at(&dir, uid)?.as_ref() != Some(&info)
    {
        return Err("daemon identity changed before shutdown".into());
    }
    let lock = match DaemonFence::try_take(directory, lock)? {
        // The lease came free before shutdown was asked for: the fence releases it again.
        Ok(_fence) => return Err("daemon identity changed before shutdown".into()),
        Err(lock) => lock,
    };
    if identity(
        &real_dir(path, uid)
            .and_then(|d| d.metadata())
            .map_err(|_| "daemon directory changed before shutdown")?,
    ) != directory
    {
        return Err("daemon directory changed before shutdown".into());
    }
    check_lock_path(&dir, &lock, uid)?;
    verify_lock_owner(&lock, info.pid)?;
    verify_daemon(&info, binary, running)?;
    // Unlike an HTTP shutdown, this cannot signal a replacement on the old listener port.
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            process.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0_u32,
        )
    } != 0
    {
        return Err(format!(
            "cannot request graceful daemon shutdown: {}",
            io::Error::last_os_error()
        ));
    }
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    let mut lock = Some(lock);
    let mut taken = None;
    let fence = loop {
        if let Some(waiting) = lock.take() {
            match DaemonFence::try_take(directory, waiting)? {
                Ok(fence) => taken = Some(fence),
                Err(waiting) => lock = Some(waiting),
            }
        }
        if taken.is_some() && process_exited(&process)? {
            break taken.take().expect("the lease was taken");
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("the daemon did not exit and release its lease".into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    if daemon_info_at(&dir, uid)?.is_some() {
        return Err("daemon state still exists after shutdown".into());
    }
    Ok((true, fence))
}

async fn verified_status(socket: SocketAddr, info: &DaemonInfo) -> Result<DaemonStatus, String> {
    use futures::StreamExt;
    use refact_runtime_api::event_bus::{Interest, Scope, Topic};

    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| "cannot build local daemon event bus client")?;
    let url = format!("http://{socket}/daemon/v1/event-bus");
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut feed = crate::daemon::chat_client::subscribe_bus(
            &http,
            &url,
            info.auth_token.as_deref(),
            vec![Interest {
                topic: Topic::DaemonIdentity,
                scope: Scope::Daemon,
                cursor: None,
                credits: None,
            }],
        )
        .await
        .map_err(|_| "cannot open authenticated daemon event bus")?;
        let mut chunks = None;
        while let Some(frame) = feed.next().await {
            let frame = frame.map_err(|_| "cannot read daemon identity frame")?;
            if frame.topic != Topic::DaemonIdentity || frame.scope != Scope::Daemon {
                continue;
            }
            if let Some(payload) = crate::daemon::chat_client::unpack(&mut chunks, frame)
                .map_err(|_| "cannot decode daemon identity frame")?
            {
                if payload
                    .get("launch_nonce")
                    .and_then(serde_json::Value::as_str)
                    != info.launch_nonce.as_deref()
                {
                    return Err("daemon launch nonce does not match".to_owned());
                }
                return serde_json::from_value(payload)
                    .map_err(|_| "cannot decode daemon identity payload".to_owned());
            }
        }
        Err("daemon event bus closed before identity".to_owned())
    })
    .await
    .map_err(|_| "daemon identity deadline expired".to_owned())?
}

fn verify_lock_owner(lock: &File, pid: u32) -> Result<(), String> {
    let m = lock
        .metadata()
        .map_err(|_| "cannot inspect daemon lease owner")?;
    let key = format!(
        "{:02x}:{:02x}:{}",
        libc::major(m.dev()),
        libc::minor(m.dev()),
        m.ino()
    );
    let pid = pid.to_string();
    use std::io::BufRead;
    let entries = File::open("/proc/locks").map_err(|_| "cannot inspect daemon lease ownership")?;
    for line in io::BufReader::new(entries).lines() {
        let line = line.map_err(|_| "cannot read daemon lease ownership")?;
        let mut fields = line.split_ascii_whitespace().skip(1);
        if fields.next() == Some("FLOCK")
            && fields.next() == Some("ADVISORY")
            && fields.next() == Some("WRITE")
            && fields.next() == Some(pid.as_str())
            && fields.next() == Some(key.as_str())
        {
            return Ok(());
        }
    }
    Err("the registered daemon PID does not hold daemon.lock".into())
}

fn daemon_pidfd(pid: u32) -> Result<OwnedFd, String> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0_u32) };
    if fd < 0 {
        return Err(format!(
            "cannot pin the daemon process: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as _) })
}

fn process_exited(process: &OwnedFd) -> Result<bool, String> {
    let mut fd = libc::pollfd {
        fd: process.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut fd, 1, 0) } < 0 {
        return Err(format!(
            "cannot confirm daemon exit: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(fd.revents & libc::POLLIN != 0)
}
fn daemon_info_at(dir: &File, uid: u32) -> Result<Option<DaemonInfo>, String> {
    let path = at(dir, OsStr::new("daemon.json"));
    let Some(meta) =
        optional(fs::symlink_metadata(&path)).map_err(|_| "cannot inspect daemon.json")?
    else {
        return Ok(None);
    };
    if !owned_file(&meta, uid) {
        return Err("daemon.json is not a single-link file owned by the current user".into());
    }
    let bytes = read_snapshot(&path, &meta.into()).map_err(|_| "cannot safely read daemon.json")?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "cannot decode daemon.json".into())
}

fn try_daemon_lock(lock: &File) -> Result<bool, String> {
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(error) => Err(format!("cannot check daemon.lock: {error}")),
    }
}

fn pid_exists(pid: u32) -> Result<bool, String> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err("daemon metadata has an invalid PID".into());
    }
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return Ok(true);
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err("could not confirm daemon PID liveness".into()),
    }
}

fn verify_daemon(info: &DaemonInfo, binary: &Path, running: Identity) -> Result<(), String> {
    if info.pid == std::process::id() || !pid_exists(info.pid)? {
        return Err("cannot confirm a separate live daemon process".into());
    }
    let proc = PathBuf::from(format!("/proc/{}/exe", info.pid));
    if fs::read_link(&proc).ok().as_deref() != Some(binary)
        || fs::metadata(&proc).ok().as_ref().map(identity) != Some(running)
    {
        return Err("the live daemon was not started from this installation binary".into());
    }
    Ok(())
}

fn daemon_socket(info: &DaemonInfo) -> Result<SocketAddr, String> {
    let ip = info
        .bind
        .parse::<IpAddr>()
        .map_err(|_| "daemon bind is not a literal local address")?;
    let ip = match ip {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    if !ip.is_loopback() || info.port == 0 {
        return Err("daemon endpoint is not local".into());
    }
    Ok(SocketAddr::new(ip, info.port))
}
