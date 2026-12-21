mod certificate;
mod network;
mod pairing;
mod standalone;
pub(super) mod worker;
pub use network::{
    Network, NetworkSettings, NetworkHost, NetworkServer, direct_host, standalone_control_port,
};
#[cfg(test)]
mod tests;

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio_util::sync::CancellationToken;
use axum::{Extension, Router};
use hyper::server::accept::Accept;
use hyper::server::conn::{AddrIncoming, AddrStream};
use serde::{Deserialize, Serialize};
use tokio_rustls::TlsAcceptor;
use tower::Layer;

use crate::app_state::AppState;
use crate::host::auth_tokens::browser_origin::{verify_browser_same_origin, TrustedTransport};
use super::{local_mdns_browser_host, GuiPublicOriginCandidates};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Certificate {
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpsConfig {
    pub enabled: bool,
    pub port: u16,
    pub certificate: Certificate,
    #[serde(skip)]
    bound_port: Option<u16>,
}

impl Default for HttpsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 0,
            certificate: Certificate::Auto,
            bound_port: None,
        }
    }
}

impl HttpsConfig {
    pub fn transport(self) -> TrustedTransport {
        if self.enabled {
            TrustedTransport::Https
        } else {
            TrustedTransport::Http
        }
    }

    pub fn public_port(self, http_port: u16) -> u16 {
        if self.enabled {
            self.bound_port.unwrap_or(self.port)
        } else {
            http_port
        }
    }

    pub fn mdns_origin(self, http_port: u16) -> String {
        format!(
            "{}://{}:{}",
            self.transport().scheme(),
            local_mdns_browser_host(),
            self.public_port(http_port)
        )
    }

    pub fn browser_origin(self, ip: IpAddr, http_port: u16) -> String {
        if ip.is_loopback() {
            format!(
                "{}://{}",
                self.transport().scheme(),
                SocketAddr::new(ip, self.public_port(http_port))
            )
        } else {
            self.mdns_origin(http_port)
        }
    }

    pub fn candidates(self, ip: IpAddr, http_port: u16) -> GuiPublicOriginCandidates {
        if !self.enabled {
            return GuiPublicOriginCandidates {
                origins: vec![format!("http://127.0.0.1:{http_port}")],
            };
        }
        let origin = self.browser_origin(ip, http_port);
        GuiPublicOriginCandidates {
            origins: vec![origin],
        }
    }

    pub fn validate_bind(self, ip: IpAddr) -> Result<(), String> {
        if self.enabled && ip != ip.to_canonical() {
            return Err(format!(
                "automatic HTTPS requires a native IPv4 or IPv6 address, not {ip}"
            ));
        }
        if self.enabled
            && ip.is_loopback()
            && ip != std::net::Ipv4Addr::LOCALHOST
            && ip != std::net::Ipv6Addr::LOCALHOST
        {
            return Err(format!(
                "automatic HTTPS does not cover {ip}; bind 127.0.0.1 or ::1 for loopback"
            ));
        }
        Ok(())
    }

    pub async fn bind(
        &mut self,
        ip: IpAddr,
        config_dir: &Path,
        standalone: Option<AppState>,
    ) -> Result<Option<Listener>, String> {
        self.bound_port = None;
        if !self.enabled {
            return Ok(None);
        }
        self.validate_bind(ip)?;
        let addr = SocketAddr::new(ip, self.port);
        let incoming = bind_socket(addr)?;
        let credentials = Credentials::load(config_dir, standalone).await?;
        self.bound_port = Some(incoming.local_addr().port());
        tracing::info!("HTTPS listening on {}", incoming.local_addr());
        Ok(Some(Listener {
            incoming,
            credentials,
        }))
    }
}

fn bind_socket(addr: SocketAddr) -> Result<AddrIncoming, String> {
    AddrIncoming::bind(&addr).map_err(|e| format!("bind HTTPS at {addr}: {e}"))
}

async fn load_material(dir: PathBuf, password: bool) -> Result<certificate::Material, String> {
    tokio::task::spawn_blocking(move || {
        certificate::load(&dir, &local_mdns_browser_host(), password)
            .map_err(|e| format!("initialize HTTPS in {}: {e}", dir.display()))
    })
    .await
    .map_err(|e| format!("HTTPS initialization task: {e}"))?
}

pub struct Listener {
    incoming: AddrIncoming,
    credentials: Credentials,
}

struct Credentials {
    dir: PathBuf,
    acceptor: TlsAcceptor,
    ca: Bytes,
    owner: Option<(AppState, Arc<str>)>,
    expires_at_ms: u64,
}

impl Listener {
    pub fn local_addr(&self) -> SocketAddr {
        self.incoming.local_addr()
    }
    pub fn ca_der(&self) -> &[u8] {
        &self.credentials.ca
    }

    pub async fn internal(port: u16, config_dir: &Path) -> Result<Self, String> {
        let mut config = HttpsConfig {
            port,
            ..Default::default()
        };
        config
            .bind(LOOPBACK, config_dir, None)
            .await?
            .ok_or("internal TLS disabled".into())
    }

    pub async fn serve_internal(
        self,
        router: Router,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<(), String> {
        let mut server = TlsServer::new(
            Some(Sockets {
                main: self.incoming,
                local: None,
            }),
            Some(self.credentials),
            router,
        );
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return server.drain().await,
                step = server.step() => step?,
            }
        }
    }
}

impl Credentials {
    async fn load(config_dir: &Path, standalone: Option<AppState>) -> Result<Self, String> {
        let dir = config_dir.join("tls");
        let material = load_material(dir.clone(), standalone.is_some()).await?;
        Ok(Self {
            dir,
            acceptor: material.acceptor,
            ca: material.ca,
            owner: standalone.zip(material.password),
            expires_at_ms: material.expires_at_ms,
        })
    }

    async fn renew(&mut self, now_ms: u64) -> Result<(), String> {
        if self.expires_at_ms.saturating_sub(now_ms)
            > Duration::from_secs(30 * 86400).as_millis() as u64
        {
            return Ok(());
        }
        let updated = load_material(self.dir.clone(), false).await?;
        if updated.ca != self.ca {
            return Err("Local CA changed; restart and verify the new CA before use".into());
        }
        if updated.expires_at_ms <= self.expires_at_ms {
            return Err("Local CA expires soon; replace it and update client trust".into());
        }
        self.acceptor = updated.acceptor;
        self.expires_at_ms = updated.expires_at_ms;
        tracing::info!("Renewed HTTPS certificate in {}", self.dir.display());
        Ok(())
    }
}

const LOOPBACK: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

fn ca_response(ca: Bytes) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=refact-ca.crt",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        ca,
    )
        .into_response()
}

async fn tls_boundary(mut request: Request<Body>, next: Next<Body>) -> Response {
    if request.headers().get_all(header::HOST).iter().count() > 1 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(authority) = request.uri().authority() {
        let Ok(host) = HeaderValue::from_str(authority.as_str()) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if request
            .headers()
            .get(header::HOST)
            .is_some_and(|v| v != host)
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        request.headers_mut().insert(header::HOST, host);
    }
    let headers = request.headers();
    if (headers.contains_key(header::ORIGIN)
        && verify_browser_same_origin(headers, TrustedTransport::Https).is_err())
        || (!matches!(*request.method(), Method::GET | Method::HEAD)
            && headers.contains_key("sec-fetch-site")
            && !headers.contains_key(header::ORIGIN))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    request.extensions_mut().insert(TrustedTransport::Https);
    let mut response = next.run(request).await;
    for (name, value) in response.headers_mut() {
        if name == header::SET_COOKIE
            && !value
                .as_bytes()
                .split(|b| *b == b';')
                .skip(1)
                .any(|attr| attr.trim_ascii().eq_ignore_ascii_case(b"secure"))
        {
            let mut bytes = value.as_bytes().to_vec();
            bytes.extend_from_slice(b"; Secure");
            *value =
                HeaderValue::from_bytes(&bytes).expect("appending a constant cookie attribute");
            value.set_sensitive(true);
        }
    }
    response
}

struct Sockets {
    main: AddrIncoming,
    local: Option<AddrIncoming>,
}

impl Sockets {
    fn bind(addr: SocketAddr, shared: bool) -> Result<Self, String> {
        let (main, covers_local) = if shared && addr.ip() == std::net::Ipv6Addr::UNSPECIFIED {
            let tcp = std::net::TcpListener::bind(addr)
                .map_err(|e| format!("bind HTTPS at {addr}: {e}"))?;
            let dual = !socket2::SockRef::from(&tcp)
                .only_v6()
                .map_err(|e| format!("inspect {addr}: {e}"))?;
            tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
            let tcp = tokio::net::TcpListener::from_std(tcp).map_err(|e| e.to_string())?;
            (
                AddrIncoming::from_listener(tcp).map_err(|e| e.to_string())?,
                dual,
            )
        } else {
            (
                bind_socket(addr)?,
                addr.ip() == LOOPBACK || addr.ip() == std::net::Ipv4Addr::UNSPECIFIED,
            )
        };
        let local = if shared && !covers_local {
            let control = SocketAddr::new(LOOPBACK, main.local_addr().port());
            Some(
                AddrIncoming::bind(&control)
                    .map_err(|e| format!("bind local HTTP at {control}: {e}"))?,
            )
        } else {
            None
        };
        Ok(Self {
            main,
            local,
        })
    }

    async fn accept(&mut self) -> Result<(AddrStream, bool), String> {
        async fn accept_one(socket: &mut AddrIncoming) -> Result<AddrStream, String> {
            futures::future::poll_fn(|cx| std::pin::Pin::new(&mut *socket).poll_accept(cx))
                .await
                .ok_or("listener closed")?
                .map_err(|e| format!("accept connection: {e}"))
        }
        if let Some(local) = &mut self.local {
            tokio::select! {
                result = accept_one(local) => Ok((result?, false)),
                result = accept_one(&mut self.main) => Ok((result?, true)),
            }
        } else {
            Ok((accept_one(&mut self.main).await?, true))
        }
    }
}

struct TlsServer {
    sockets: Option<Sockets>,
    credentials: Option<Credentials>,
    plain: Option<standalone::Plain>,
    router: Router,
    tasks: tokio::task::JoinSet<()>,
    handshakes: Arc<tokio::sync::Semaphore>,
    local_handshakes: Arc<tokio::sync::Semaphore>,
    retire: CancellationToken,
    shutdown: CancellationToken,
    renewal: tokio::time::Interval,
}

impl TlsServer {
    fn new(sockets: Option<Sockets>, credentials: Option<Credentials>, router: Router) -> Self {
        Self {
            sockets,
            credentials,
            plain: None,
            router,
            tasks: tokio::task::JoinSet::new(),
            handshakes: Arc::new(tokio::sync::Semaphore::new(64)),
            local_handshakes: Arc::new(tokio::sync::Semaphore::new(64)),
            retire: CancellationToken::new(),
            shutdown: CancellationToken::new(),
            renewal: tokio::time::interval(Duration::from_secs(24 * 3600)),
        }
    }

    fn retire_connections(&mut self) {
        self.retire.cancel();
        self.retire = CancellationToken::new();
    }

    async fn drain(mut self) -> Result<(), String> {
        self.sockets = None;
        self.shutdown.cancel();
        self.retire.cancel();
        while let Some(result) = self.tasks.join_next().await {
            result.map_err(|e| format!("HTTPS connection task: {e}"))?;
        }
        Ok(())
    }

    fn step(&mut self) -> futures::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(self.accept_or_renew())
    }

    async fn accept_or_renew(&mut self) -> Result<(), String> {
        let standalone = self.plain.is_some();
        let incoming = async {
            let Some(sockets) = &mut self.sockets else {
                return std::future::pending().await;
            };
            let permit = if standalone {
                None
            } else {
                Some(
                    self.handshakes
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|e| e.to_string())?,
                )
            };
            let (stream, main) = sockets.accept().await?;
            Ok::<_, String>((stream, main, permit))
        };
        let (stream, main, permit) = tokio::select! {
            biased;
            _ = self.renewal.tick() => {
                if let Some(credentials) = &mut self.credentials {
                    if let Err(error) = credentials.renew(crate::host::clock::now_ms()).await {
                        tracing::error!("HTTPS renewal: {error}");
                    }
                }
                return Ok(());
            }
            Some(result) = self.tasks.join_next(), if !self.tasks.is_empty() => return result.map_err(|e|format!("HTTPS connection task: {e}")),
            result = incoming => result?,
        };
        let peer = stream.remote_addr();
        let permit = match permit {
            Some(permit) => permit,
            None => {
                let local = self
                    .plain
                    .as_ref()
                    .and_then(|p| p.local_for(peer, stream.local_addr()));
                let slots = if local.is_some() {
                    &self.local_handshakes
                } else {
                    &self.handshakes
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    return Ok(());
                };
                permit
            }
        };
        let acceptor = self
            .credentials
            .as_ref()
            .filter(|_| main)
            .map(|c| c.acceptor.clone());
        let service = Extension(ConnectInfo(peer)).layer(self.router.clone());
        let retire = self.retire.clone();
        let plain = self.plain.clone();
        let shutdown = self.shutdown.clone();
        self.tasks.spawn(async move {
            let mut stream = stream;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            if let Some(plain) = plain {
                let mut byte = [0u8];
                let peek = futures::future::poll_fn(|cx| stream.poll_peek(cx, &mut tokio::io::ReadBuf::new(&mut byte)));
                tokio::select! {
                    _ = retire.cancelled() => return,
                    result = tokio::time::timeout_at(deadline, peek) => if !matches!(result, Ok(Ok(1))) { return; },
                }
                if byte[0].is_ascii_uppercase() {
                    plain.serve(stream, permit, shutdown, retire).await;
                    return;
                }
            }
            let Some(acceptor) = acceptor else {return;};
            let result = tokio::select! {
                _ = retire.cancelled() => return,
                result = tokio::time::timeout_at(deadline,acceptor.accept(stream)) => result,
            };
            drop(permit);
            let stream = match result {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => { tracing::debug!("TLS handshake failed: {e}"); return; },
                Err(_) => { tracing::debug!("TLS handshake timed out"); return; },
            };
            let connection = hyper::server::conn::Http::new().serve_connection(stream,service);
            tokio::pin!(connection);
            tokio::select! {
                result = &mut connection => if let Err(e) = result { tracing::debug!("HTTPS connection: {e}"); },
                _ = retire.cancelled() => {
                    // A local HTTPS tab may itself have issued the change. Never drain remote streams.
                    if peer.ip().is_loopback() {
                        connection.as_mut().graceful_shutdown();
                        let _ = tokio::time::timeout(Duration::from_secs(2),connection).await;
                    }
                }
            }
        });
        Ok(())
    }
}
