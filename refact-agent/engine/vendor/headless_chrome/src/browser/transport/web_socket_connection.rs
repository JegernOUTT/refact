use std::net::TcpStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use log::debug;
use tungstenite::http::Response;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use url::Url;

use crate::types::{Message, parse_raw_message};

const SOCKET: mio::Token = mio::Token(0);
const WAKE: mio::Token = mio::Token(1);

#[cfg(feature = "rustls-tls-webpki-roots")]
static RUSTLS_INIT: std::sync::Once = std::sync::Once::new();

#[cfg(feature = "rustls-tls-webpki-roots")]
fn init_rustls_provider() {
    RUSTLS_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(feature = "rustls-tls-webpki-roots")]
fn add_root_certificates(
    roots: &mut rustls::RootCertStore,
    root_cert: Option<&[u8]>,
) -> Result<()> {
    use std::io::Cursor;

    let Some(cert_bytes) = root_cert else {
        return Ok(());
    };

    if cert_bytes.starts_with(b"-----BEGIN CERTIFICATE-----") {
        let mut reader = Cursor::new(cert_bytes);

        for cert in rustls_pemfile::certs(&mut reader) {
            roots.add(cert?)?;
        }
    } else {
        roots.add(rustls::pki_types::CertificateDer::from(cert_bytes.to_vec()))?;
    }

    Ok(())
}

fn set_read_timeout(stream: &mut MaybeTlsStream<TcpStream>) -> Result<()> {
    let tcp_stream = match stream {
        MaybeTlsStream::Plain(s) => s,

        #[cfg(any(
            feature = "rustls-tls-native-roots",
            feature = "rustls-tls-webpki-roots"
        ))]
        MaybeTlsStream::Rustls(s) => &mut s.sock,

        #[cfg(feature = "native-tls")]
        MaybeTlsStream::NativeTls(s) => s.get_mut(),

        #[allow(unreachable_patterns)]
        _ => {
            return Err(anyhow::anyhow!("unsupported websocket stream type"));
        }
    };

    tcp_stream.set_read_timeout(None)?;
    tcp_stream.set_write_timeout(Some(Duration::from_millis(100)))?;

    Ok(())
}

const QUEUED: u8 = 0;
const WRITING: u8 = 1;
const COMPLETED: u8 = 2;
const CANCELLED: u8 = 3;

// A single socket owner avoids read-mutex starvation. Both the queue and writes are bounded.
struct Outgoing {
    text: String,
    deadline: Instant,
    done: mpsc::Sender<Result<()>>,
    state: Arc<AtomicU8>,
}

fn prepare_write(
    deadline: Instant,
    frame: impl FnOnce() -> tungstenite::Message,
    now: impl FnOnce() -> Instant,
) -> Option<(tungstenite::Message, Instant)> {
    let frame = frame();
    let now = now();
    (now < deadline).then_some((frame, now))
}

pub struct WebSocketConnection {
    outgoing: mpsc::SyncSender<Outgoing>,
    wake: Arc<mio::Waker>,
    #[cfg(test)]
    iterations: Arc<std::sync::atomic::AtomicUsize>,
    stopped: Arc<AtomicBool>,
    socket: TcpStream,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for WebSocketConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("WebSocketConnection")
            .finish_non_exhaustive()
    }
}

fn tcp(stream: &mut MaybeTlsStream<TcpStream>) -> Result<&mut TcpStream> {
    match stream {
        MaybeTlsStream::Plain(s) => Ok(s),
        #[cfg(any(
            feature = "rustls-tls-native-roots",
            feature = "rustls-tls-webpki-roots"
        ))]
        MaybeTlsStream::Rustls(s) => Ok(&mut s.sock),
        #[cfg(feature = "native-tls")]
        MaybeTlsStream::NativeTls(s) => Ok(s.get_mut()),
        #[allow(unreachable_patterns)]
        _ => Err(anyhow::anyhow!("unsupported websocket stream")),
    }
}

fn transient(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    )
}

// try_io is essential on Windows: a WouldBlock from a cloned TCP handle must
// rearm mio's readiness registration as well as the websocket's TLS state.
fn readiness_io<T>(
    socket: &mio::net::TcpStream,
    operation: impl FnOnce() -> tungstenite::Result<T>,
) -> tungstenite::Result<T> {
    let mut result = None;
    socket
        .try_io(|| match operation() {
            Err(tungstenite::Error::Io(e)) => Err(e),
            other => {
                result = Some(other);
                Ok(())
            }
        })
        .map_err(tungstenite::Error::Io)?;
    result.expect("successful readiness operation has a result")
}

impl WebSocketConnection {
    pub fn new(
        ws_url: &Url,
        _process_id: Option<u32>,
        messages_tx: mpsc::Sender<Message>,
        root_cert: Option<Vec<u8>>,
    ) -> Result<Self> {
        let (mut connection, _) =
            Self::websocket_connection_with_root_cert(ws_url, root_cert.as_deref())?;
        let socket = tcp(connection.get_mut())?.try_clone()?;
        tcp(connection.get_mut())?.set_nonblocking(true)?;
        let mut poll = mio::Poll::new()?;
        let mut readiness = mio::net::TcpStream::from_std(socket.try_clone()?);
        poll.registry()
            .register(&mut readiness, SOCKET, mio::Interest::READABLE)?;
        let wake = Arc::new(mio::Waker::new(poll.registry(), WAKE)?);
        let (outgoing, rx) = mpsc::sync_channel::<Outgoing>(64);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        #[cfg(test)]
        let iterations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        #[cfg(test)]
        let owner_iterations = Arc::clone(&iterations);
        let thread = std::thread::spawn(move || {
            let mut events = mio::Events::with_capacity(8);
            let mut pending: Option<(Outgoing, Instant)> = None;
            let mut writable = false;
            let mut flush_deadline = None;
            'owner: while !stop.load(Ordering::Acquire) {
                #[cfg(test)]
                owner_iterations.fetch_add(1, Ordering::SeqCst);
                if pending.as_ref().is_some_and(|(_, d)| Instant::now() >= *d)
                    || flush_deadline.is_some_and(|d| Instant::now() >= d)
                {
                    break;
                }
                // Drain the websocket, not just the TCP socket: TLS and tungstenite may
                // already hold complete frames even when the OS reports no readiness.
                let mut drained = false;
                for _ in 0..64 {
                    if stop.load(Ordering::Acquire)
                        || pending.as_ref().is_some_and(|(_, d)| Instant::now() >= *d)
                        || flush_deadline.is_some_and(|d| Instant::now() >= d)
                    {
                        break 'owner;
                    }
                    match readiness_io(&readiness, || connection.read()) {
                        Ok(tungstenite::Message::Text(text)) => {
                            if let Ok(message) = parse_raw_message(&text) {
                                if messages_tx.send(message).is_err() {
                                    break 'owner;
                                }
                            }
                        }
                        Ok(tungstenite::Message::Close(_)) => break 'owner,
                        Ok(_) => {}
                        Err(tungstenite::Error::Io(e)) if transient(&e) => {
                            if e.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            drained = true;
                            break;
                        }
                        Err(_) => break 'owner,
                    }
                }
                let mut queue_drained = false;
                if pending.is_none() && flush_deadline.is_none() {
                    // At most one accepted frame is outstanding. Never resubmit a frame
                    // after WouldBlock: tungstenite retains it for flush().
                    for _ in 0..16 {
                        let Ok(request) = rx.try_recv() else {
                            queue_drained = true;
                            break;
                        };
                        if request
                            .state
                            .compare_exchange(QUEUED, WRITING, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                        {
                            continue;
                        }
                        let Some((frame, now)) = prepare_write(
                            request.deadline,
                            || tungstenite::Message::text(request.text.clone()),
                            Instant::now,
                        ) else {
                            request.state.store(CANCELLED, Ordering::Release);
                            let _ = request.done.send(Err(super::CommandTimeout {
                                method: "websocket send",
                                effect_unknown: false,
                            }
                            .into()));
                            continue;
                        };
                        let limit = request.deadline.min(now + Duration::from_millis(100));
                        let result = readiness_io(&readiness, || connection.send(frame));
                        match result {
                            Ok(()) => {
                                request.state.store(COMPLETED, Ordering::Release);
                                let _ = request.done.send(Ok(()));
                            }
                            Err(tungstenite::Error::Io(e)) if transient(&e) => {
                                pending = Some((request, limit));
                                break;
                            }
                            Err(e) => {
                                request.state.store(COMPLETED, Ordering::Release);
                                let _ = request.done.send(Err(e.into()));
                                break 'owner;
                            }
                        }
                    }
                }
                // Never continue a partial command after its absolute write budget.
                if pending.as_ref().is_some_and(|(_, d)| Instant::now() >= *d)
                    || flush_deadline.is_some_and(|d| Instant::now() >= d)
                {
                    break;
                }
                // Also flush automatic pong/control frames, even without a command.
                match readiness_io(&readiness, || connection.flush()) {
                    Ok(()) => {
                        flush_deadline = None;
                        if let Some((request, _)) = pending.take() {
                            request.state.store(COMPLETED, Ordering::Release);
                            let _ = request.done.send(Ok(()));
                        }
                    }
                    Err(tungstenite::Error::Io(e)) if transient(&e) => {
                        flush_deadline
                            .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
                    }
                    Err(_) => break,
                }
                let limit = pending.as_ref().map(|(_, d)| *d).or(flush_deadline);
                if limit.is_some_and(|d| Instant::now() >= d) {
                    break;
                }
                let needs_write = limit.is_some();
                if needs_write != writable {
                    let interest = if needs_write {
                        mio::Interest::READABLE.add(mio::Interest::WRITABLE)
                    } else {
                        mio::Interest::READABLE
                    };
                    if poll
                        .registry()
                        .reregister(&mut readiness, SOCKET, interest)
                        .is_err()
                    {
                        break;
                    }
                    writable = needs_write;
                }
                // A full drain/work batch may leave buffered work, so do not sleep.
                if !drained || (!needs_write && !queue_drained) {
                    continue;
                }
                let timeout = limit.map(|d| d.saturating_duration_since(Instant::now()));
                match poll.poll(&mut events, timeout) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            stop.store(true, Ordering::Release);
            let _ = tcp(connection.get_mut()).map(|s| s.shutdown(std::net::Shutdown::Both));
            let _ = messages_tx.send(Message::ConnectionShutdown);
        });
        Ok(Self {
            outgoing,
            wake,
            #[cfg(test)]
            iterations,
            stopped,
            socket,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Interrupt I/O immediately without waiting for the socket owner.
    pub fn interrupt(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.wake.wake();
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }

    pub fn shutdown(&self) {
        self.interrupt();
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }

    pub fn send_message(&self, message_text: &str, deadline: Instant) -> Result<()> {
        let _profile = SendProfile(super::profiling_enabled().then(Instant::now));
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(AtomicU8::new(QUEUED));
        let mut request = Outgoing {
            text: message_text.to_owned(),
            deadline,
            done: tx,
            state: Arc::clone(&state),
        };
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Err(super::ConnectionClosed {}.into());
            }
            if Instant::now() >= deadline {
                return Err(super::CommandTimeout {
                    method: "websocket send",
                    effect_unknown: false,
                }
                .into());
            }
            match self.outgoing.try_send(request) {
                Ok(()) => {
                    if self.wake.wake().is_err() {
                        self.interrupt();
                    }
                    break;
                }
                Err(mpsc::TrySendError::Full(r)) => {
                    request = r;
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(super::ConnectionClosed {}.into());
                }
            }
        }
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                if e.downcast_ref::<super::CommandTimeout>().is_some() {
                    Err(e)
                } else {
                    Err(super::CommandTimeout {
                        method: "websocket send",
                        effect_unknown: true,
                    }
                    .into())
                }
            }
            Err(_) => {
                let queued = state
                    .compare_exchange(QUEUED, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
                // Only an actually writing command can have partially reached Chrome.
                // Completed sends need no interruption even if completion raced our receive.
                if !queued && state.load(Ordering::Acquire) == WRITING {
                    self.interrupt();
                }
                Err(super::CommandTimeout {
                    method: "websocket send",
                    effect_unknown: !queued && state.load(Ordering::Acquire) != CANCELLED,
                }
                .into())
            }
        }
    }

    pub fn websocket_connection_with_root_cert(
        ws_url: &Url,
        root_cert: Option<&[u8]>,
    ) -> Result<(
        tungstenite::WebSocket<MaybeTlsStream<TcpStream>>,
        Response<Option<Vec<u8>>>,
    )> {
        let config = Some(
            WebSocketConfig::default()
                .accept_unmasked_frames(true)
                .max_message_size(None)
                .max_frame_size(None),
        );

        // Never perform an unbounded OS DNS lookup. Localhost is resolved without DNS;
        // other hostname users must supply an already resolved numeric endpoint.
        let host = ws_url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("missing websocket host"))?;
        let ip = if host.eq_ignore_ascii_case("localhost") {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        } else {
            host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
                .map_err(|_| anyhow::anyhow!("bounded CDP connection requires a numeric IP endpoint or localhost; resolve other hostnames before connecting"))?
        };
        anyhow::ensure!(
            matches!(ws_url.scheme(), "ws" | "wss"),
            "CDP endpoint must use ws or wss"
        );
        let default_deadline = Instant::now() + Duration::from_secs(30);
        let deadline = super::COMMAND_DEADLINE.with(|d| {
            d.get()
                .map_or(default_deadline, |r| r.min(default_deadline))
        });
        let timeout_error = || super::CommandTimeout {
            method: "websocket connect",
            effect_unknown: false,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error().into());
        }
        let address = std::net::SocketAddr::new(
            ip,
            ws_url
                .port_or_known_default()
                .ok_or_else(|| anyhow::anyhow!("missing websocket port"))?,
        );
        let tcp = TcpStream::connect_timeout(&address, remaining).map_err(|error| {
            if Instant::now() >= deadline || error.kind() == std::io::ErrorKind::TimedOut {
                anyhow::Error::from(timeout_error())
            } else {
                error.into()
            }
        })?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error().into());
        }
        tcp.set_read_timeout(Some(remaining))?;
        tcp.set_write_timeout(Some(remaining))?;
        // Socket timeouts alone restart after each partial TLS/HTTP read. A joined,
        // cancellable watchdog enforces the same absolute deadline even for slow-drip peers.
        let interrupt = tcp.try_clone()?;
        let (stop, stopped) = mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            if stopped.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                let _ = interrupt.shutdown(std::net::Shutdown::Both);
            }
        });
        let result: Result<_> = (|| {
            use tungstenite::client::IntoClientRequest;
            #[cfg(any(
                feature = "native-tls",
                feature = "rustls-tls-native-roots",
                feature = "rustls-tls-webpki-roots"
            ))]
            #[allow(unused_mut)]
            let mut connector = None;
            if root_cert.is_some() {
                #[cfg(feature = "rustls-tls-webpki-roots")]
                {
                    init_rustls_provider();
                    let mut roots = rustls::RootCertStore::empty();
                    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                    add_root_certificates(&mut roots, root_cert)?;
                    let tls_config = rustls::ClientConfig::builder()
                        .with_root_certificates(roots)
                        .with_no_client_auth();
                    connector = Some(tungstenite::Connector::Rustls(Arc::new(tls_config)));
                }
                #[cfg(not(feature = "rustls-tls-webpki-roots"))]
                return Err(anyhow::anyhow!(
                    "root_cert requires feature rustls-tls-webpki-roots"
                ));
            }
            let request = ws_url.as_str().into_client_request()?;
            #[cfg(any(
                feature = "native-tls",
                feature = "rustls-tls-native-roots",
                feature = "rustls-tls-webpki-roots"
            ))]
            let mut client = tungstenite::client_tls_with_config(request, tcp, config, connector)?;
            #[cfg(not(any(
                feature = "native-tls",
                feature = "rustls-tls-native-roots",
                feature = "rustls-tls-webpki-roots"
            )))]
            let mut client = {
                anyhow::ensure!(
                    ws_url.scheme() == "ws",
                    "wss requires an enabled TLS feature"
                );
                tungstenite::client::client_with_config(
                    request,
                    MaybeTlsStream::Plain(tcp),
                    config,
                )?
            };
            set_read_timeout(client.0.get_mut())?;
            Ok(client)
        })();
        let _ = stop.send(());
        let _ = watchdog.join();
        if Instant::now() >= deadline {
            return Err(timeout_error().into());
        }
        debug!("WebSocket handshake finished");
        result
    }
}

impl Drop for WebSocketConnection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    #[test]
    fn idle_owner_sleeps_and_queue_wakeup_drives_real_roundtrips() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("ws://{}/test", listener.local_addr().unwrap())).unwrap();
        let (release, wait) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut ws = tungstenite::accept(socket).unwrap();
            // No incoming socket bytes can wake the owner until it dispatches a command.
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            for id in 1..=96 {
                let frame = ws.read().unwrap().into_text().unwrap();
                let call: serde_json::Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(call["id"], id, "frame replayed or reordered");
                ws.send(tungstenite::Message::text(format!(
                    r#"{{"id":{id},"result":{{}}}}"#
                )))
                .unwrap();
            }
            let _ = ws.read();
        });
        let (tx, replies) = mpsc::channel();
        let connection = WebSocketConnection::new(&url, None, tx, None).unwrap();
        // This is an iteration oracle, not a latency benchmark: the idle owner may
        // enter poll once but must not keep making progress without a wake source.
        std::thread::sleep(Duration::from_millis(30));
        let before = connection.iterations.load(Ordering::SeqCst);
        assert!(before > 0);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            connection.iterations.load(Ordering::SeqCst),
            before,
            "idle owner is polling instead of sleeping"
        );
        release.send(()).unwrap();
        let (done, cancelled_result) = mpsc::channel();
        connection
            .outgoing
            .try_send(Outgoing {
                text: r#"{"id":0,"method":"must.not.dispatch"}"#.into(),
                deadline: Instant::now() + Duration::from_secs(2),
                done,
                state: Arc::new(AtomicU8::new(CANCELLED)),
            })
            .unwrap();
        connection.wake.wake().unwrap();
        for id in 1..=96 {
            connection
                .send_message(
                    &format!(r#"{{"id":{id},"method":"Browser.getVersion"}}"#),
                    Instant::now() + Duration::from_secs(2),
                )
                .unwrap();
            match replies.recv_timeout(Duration::from_secs(2)).unwrap() {
                Message::Response(response) => assert_eq!(response.call_id, id),
                other => panic!("unexpected reply: {other:?}"),
            }
        }
        assert!(matches!(
            cancelled_result.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        connection.shutdown();
        peer.join().unwrap();
    }

    #[test]
    fn a_deadline_reached_during_frame_preparation_refuses_the_write() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);
        let clock = std::cell::Cell::new(start);
        let write = prepare_write(
            deadline,
            || {
                let frame = tungstenite::Message::text("not sent");
                clock.set(deadline);
                frame
            },
            || clock.get(),
        );
        assert!(write.is_none(), "prepared frame admitted at the cutoff");
    }

    #[test]
    fn a_queued_request_that_expires_before_the_owner_takes_it_is_never_written() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("ws://{}/test", listener.local_addr().unwrap())).unwrap();
        let peer = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut ws = tungstenite::accept(socket).unwrap();
            let mut methods = Vec::new();
            // Keep reading until the client closes: any late frame would show up here.
            while let Ok(message) = ws.read() {
                let Ok(text) = message.into_text() else {
                    continue;
                };
                let call: serde_json::Value = serde_json::from_str(&text).unwrap();
                methods.push(call["method"].as_str().unwrap().to_string());
                ws.send(tungstenite::Message::text(format!(
                    r#"{{"id":{},"result":{{}}}}"#,
                    call["id"]
                )))
                .unwrap();
            }
            methods
        });
        let (tx, replies) = mpsc::channel();
        let connection = WebSocketConnection::new(&url, None, tx, None).unwrap();
        // Wait until the socket owner is idle: it then makes no progress without a wake.
        let mut idle = connection.iterations.load(Ordering::SeqCst);
        let settle_by = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < settle_by,
                "the socket owner never went idle"
            );
            std::thread::sleep(Duration::from_millis(40));
            let now = connection.iterations.load(Ordering::SeqCst);
            if now == idle {
                break;
            }
            idle = now;
        }
        // The request enters the transport's queue while it is still in time and expires
        // there; the owner provably does not run until the wake below.
        let (done, expired) = mpsc::channel();
        let state = Arc::new(AtomicU8::new(QUEUED));
        connection
            .outgoing
            .try_send(Outgoing {
                text: r#"{"id":1,"method":"must.not.dispatch"}"#.into(),
                deadline: Instant::now() + Duration::from_millis(50),
                done,
                state: Arc::clone(&state),
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            connection.iterations.load(Ordering::SeqCst),
            idle,
            "the owner ran before the request expired"
        );
        connection.wake.wake().unwrap();
        let error = expired
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap_err();
        let timeout = error
            .downcast_ref::<super::super::CommandTimeout>()
            .unwrap();
        assert!(!timeout.effect_unknown, "nothing was written");
        assert_eq!(state.load(Ordering::Acquire), CANCELLED);
        connection
            .send_message(
                r#"{"id":2,"method":"sentinel"}"#,
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        match replies.recv_timeout(Duration::from_secs(2)).unwrap() {
            Message::Response(response) => assert_eq!(response.call_id, 2),
            other => panic!("unexpected reply: {other:?}"),
        }
        connection.shutdown();
        assert_eq!(
            peer.join().unwrap(),
            ["sentinel"],
            "the expired frame was never written"
        );
    }

    #[test]
    fn buffered_frame_batch_and_automatic_pong_are_not_stranded() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("ws://{}/test", listener.local_addr().unwrap())).unwrap();
        let peer = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut ws = tungstenite::accept(socket).unwrap();
            for id in 1..=130 {
                ws.write(tungstenite::Message::text(format!(
                    r#"{{"id":{id},"result":{{}}}}"#
                )))
                .unwrap();
            }
            ws.write(tungstenite::Message::Ping(vec![1, 2, 3].into()))
                .unwrap();
            ws.flush().unwrap();
            assert_eq!(
                ws.read().unwrap(),
                tungstenite::Message::Pong(vec![1, 2, 3].into())
            );
            // Abrupt disconnect must wake the owner and propagate shutdown once.
        });
        let (tx, replies) = mpsc::channel();
        let connection = WebSocketConnection::new(&url, None, tx, None).unwrap();
        for id in 1..=130 {
            match replies.recv_timeout(Duration::from_secs(2)).unwrap() {
                Message::Response(response) => assert_eq!(response.call_id, id),
                other => panic!("unexpected reply: {other:?}"),
            }
        }
        assert!(matches!(
            replies.recv_timeout(Duration::from_secs(2)).unwrap(),
            Message::ConnectionShutdown
        ));
        connection.shutdown();
        peer.join().unwrap();
        assert!(
            connection
                .send_message(
                    "must not replay after crash",
                    Instant::now() + Duration::from_secs(1)
                )
                .is_err()
        );
    }

    #[test]
    fn enqueued_timeout_cancels_only_request_not_healthy_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        let (outgoing, receiver) = mpsc::sync_channel(1);
        let poll = mio::Poll::new().unwrap();
        let connection = WebSocketConnection {
            outgoing,
            wake: Arc::new(mio::Waker::new(poll.registry(), WAKE).unwrap()),
            iterations: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stopped: Arc::new(AtomicBool::new(false)),
            socket,
            thread: Mutex::new(None),
        };
        let error = connection
            .send_message(
                "enqueued but owner deliberately paused",
                Instant::now() + Duration::from_millis(30),
            )
            .unwrap_err();
        assert!(
            !error
                .downcast_ref::<super::super::CommandTimeout>()
                .unwrap()
                .effect_unknown
        );
        assert!(
            !connection.stopped.load(Ordering::Acquire),
            "queued deadline retired healthy connection"
        );
        let queued = receiver
            .try_recv()
            .expect("request was never actually enqueued");
        assert_eq!(queued.state.load(Ordering::Acquire), CANCELLED);
        assert!(
            queued
                .state
                .compare_exchange(QUEUED, WRITING, Ordering::AcqRel, Ordering::Acquire)
                .is_err(),
            "cancelled request can still dispatch"
        );
        use std::io::{Read, Write};
        (&connection.socket).write_all(b"healthy").unwrap();
        let mut bytes = [0; 7];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"healthy");
    }

    #[test]
    fn stalled_upgrade_obeys_absolute_request_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!(
            "ws://localhost:{}/test",
            listener.local_addr().unwrap().port()
        ))
        .unwrap();
        let (ready, seen) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            use std::io::Read;
            let mut byte = [0; 1];
            socket.read_exact(&mut byte).unwrap();
            ready.send(()).unwrap();
            wait.recv().unwrap(); // No HTTP upgrade response, regardless of idle timeout.
        });
        let deadline = Instant::now() + Duration::from_millis(100);
        let _guard = super::super::CommandDeadlineGuard::new(deadline);
        let error =
            WebSocketConnection::websocket_connection_with_root_cert(&url, None).unwrap_err();
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
        release.send(()).unwrap();
        peer.join().unwrap();
        assert!(
            error
                .downcast_ref::<super::super::CommandTimeout>()
                .is_some(),
            "wrong handshake error: {error:#}"
        );
        assert!(Instant::now() < deadline + Duration::from_secs(2));
    }

    #[test]
    fn full_socket_queue_respects_deadline_without_dispatch() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        let (outgoing, _receiver) = mpsc::sync_channel(1);
        let (done, _result) = mpsc::channel();
        outgoing
            .send(Outgoing {
                text: "occupied".into(),
                deadline: Instant::now() + Duration::from_secs(5),
                done,
                state: Arc::new(AtomicU8::new(QUEUED)),
            })
            .unwrap();
        let poll = mio::Poll::new().unwrap();
        let connection = WebSocketConnection {
            outgoing,
            wake: Arc::new(mio::Waker::new(poll.registry(), WAKE).unwrap()),
            iterations: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stopped: Arc::new(AtomicBool::new(false)),
            socket,
            thread: Mutex::new(None),
        };
        let deadline = Instant::now() + Duration::from_millis(50);
        let error = connection
            .send_message("must not enqueue", deadline)
            .unwrap_err();
        assert!(
            !error
                .downcast_ref::<super::super::CommandTimeout>()
                .unwrap()
                .effect_unknown
        );
        assert!(Instant::now() < deadline + Duration::from_secs(1));
    }
}

// Counts calling-thread queue+write-completion latency without retaining wire data.
struct SendProfile(Option<Instant>);
impl Drop for SendProfile {
    fn drop(&mut self) {
        if let Some(start) = self.0 {
            super::PROFILE_COUNTERS.with(|cell| {
                let mut c = cell.get();
                c.send_us = c
                    .send_us
                    .saturating_add(start.elapsed().as_micros().min(u64::MAX as u128) as u64);
                cell.set(c);
            });
        }
    }
}
