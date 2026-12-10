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
pub(super) fn refused_loopback_port() -> (u16, Option<tokio::net::TcpSocket>) {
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
