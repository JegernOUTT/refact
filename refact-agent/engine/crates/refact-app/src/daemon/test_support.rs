use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use tokio::net::TcpListener;
use tokio_util::task::AbortOnDropHandle;

use super::state::DaemonState;

/// A loopback port whose connects are refused, as the port of a daemon that died is. Keep the
/// returned socket alive for as long as the port must stay refused.
///
/// Linux answers a SYN aimed at a bound but unlistened socket with RST, so there the socket
/// reserves the port for the whole test. XNU (macOS) silently drops such a SYN, which turns
/// the probe into a connect timeout, so elsewhere the port is released again, exactly as a
/// crashed daemon leaves it. Another process may then claim the released port; a test that
/// expects a refusal fails rather than passes when that happens.
pub(crate) fn refused_loopback_port() -> (u16, Option<tokio::net::TcpSocket>) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    if cfg!(target_os = "linux") {
        (port, Some(socket))
    } else {
        drop(socket);
        (port, None)
    }
}

/// A file name whose exact bytes must survive the path handling under test: `prefix`, a
/// marker, then `suffix`. Linux file names are arbitrary bytes, so there the marker is not
/// UTF-8 at all and a lossy conversion would change it. APFS (macOS) refuses such a name with
/// EILSEQ but stores a name in the Unicode form it was given, so there the marker is a
/// decomposed (NFD) `é`: it checks that the bytes survive without Unicode normalization. It
/// cannot detect lossiness, since a lossy conversion keeps valid UTF-8 as it is.
#[cfg(unix)]
pub(super) fn native_file_name(prefix: &str, suffix: &str) -> std::ffi::OsString {
    let mut name = prefix.as_bytes().to_vec();
    name.extend_from_slice(NATIVE_NAME_MARKER);
    name.extend_from_slice(suffix.as_bytes());
    std::os::unix::ffi::OsStringExt::from_vec(name)
}

#[cfg(all(unix, not(target_os = "macos")))]
const NATIVE_NAME_MARKER: &[u8] = b"\xff";
#[cfg(target_os = "macos")]
const NATIVE_NAME_MARKER: &[u8] = "e\u{301}".as_bytes();

/// Whether `path` still carries the marker of [`native_file_name`] byte for byte.
#[cfg(unix)]
pub(super) fn keeps_native_marker(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str()
        .as_bytes()
        .windows(NATIVE_NAME_MARKER.len())
        .any(|window| window == NATIVE_NAME_MARKER)
}

/// Holds the workspace lease of `root` as a foreign engine with `holder_pid`, keeping engine
/// locks in a temporary directory instead of the user's cache. Hold the guard under
/// `serial(daemon)`: it overrides a process-wide environment variable.
pub(super) struct ForeignWorkspaceLease {
    root: std::path::PathBuf,
    lease: Option<super::lock::WorkspaceLease>,
    previous_locks_dir: Option<std::ffi::OsString>,
    _locks: tempfile::TempDir,
}

impl ForeignWorkspaceLease {
    pub(super) fn hold(root: &std::path::Path, holder_pid: u32) -> Self {
        let locks = tempfile::tempdir().unwrap();
        let previous_locks_dir = std::env::var_os(super::lock::ENGINE_LOCKS_DIR_ENV);
        std::env::set_var(super::lock::ENGINE_LOCKS_DIR_ENV, locks.path());
        let root = super::lock::normalize_workspace_roots(
            &super::paths::cache_root(),
            std::slice::from_ref(&root.to_path_buf()),
        )
        .into_iter()
        .next()
        .unwrap();
        let mut guard = Self {
            root,
            lease: None,
            previous_locks_dir,
            _locks: locks,
        };
        guard.hand_over(holder_pid);
        guard
    }

    pub(super) fn hand_over(&mut self, holder_pid: u32) {
        self.lease = None;
        let mut info =
            super::lock::WorkspaceLeaseInfo::for_current_process(9101, 9102, "refact-lsp");
        info.pid = holder_pid;
        self.lease = Some(
            super::lock::try_acquire_workspace_lease(&self.root, &info)
                .expect("the test must be able to take the workspace lease"),
        );
    }
}

impl Drop for ForeignWorkspaceLease {
    fn drop(&mut self) {
        self.lease = None;
        match self.previous_locks_dir.take() {
            Some(value) => std::env::set_var(super::lock::ENGINE_LOCKS_DIR_ENV, value),
            None => std::env::remove_var(super::lock::ENGINE_LOCKS_DIR_ENV),
        }
    }
}

/// Serves the daemon's router for worker callbacks, with every runtime the binary installs
/// ([`crate::install_runtimes`]).
pub(super) async fn serve_worker_callbacks(
    state: &Arc<DaemonState>,
) -> (Router, AbortOnDropHandle<Result<(), hyper::Error>>) {
    crate::install_runtimes();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    state.supervisor.set_daemon_port(port).await;
    let router = super::server::make_router(state.clone(), port);
    let server = hyper::Server::from_tcp(listener.into_std().unwrap())
        .unwrap()
        .serve(
            router
                .clone()
                .into_make_service_with_connect_info::<SocketAddr>(),
        );
    (router, AbortOnDropHandle::new(tokio::spawn(server)))
}
