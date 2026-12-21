mod certificate;
mod network;
mod pairing;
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
use hyper::server::conn::AddrIncoming;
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
        let dir = config_dir.join("tls");
        let material = load_material(dir.clone(), standalone.is_some()).await?;
        self.bound_port = Some(incoming.local_addr().port());
        tracing::info!("HTTPS listening on {}", incoming.local_addr());
        Ok(Some(Listener {
            incoming,
            dir,
            acceptor: material.acceptor,
            ca: material.ca,
            owner: standalone.zip(material.password),
            expires_at_ms: material.expires_at_ms,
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
        &self.ca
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
        tracing::info!("Renewed HTTPS certificate for {}", self.local_addr());
        Ok(())
    }

    pub async fn serve_internal(
        self,
        router: Router,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<(), String> {
        let mut server = TlsServer::new(Some(self), router);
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

struct TlsServer {
    listener: Option<Listener>,
    router: Router,
    tasks: tokio::task::JoinSet<()>,
    handshakes: Arc<tokio::sync::Semaphore>,
    retire: CancellationToken,
    renewal: tokio::time::Interval,
}

impl TlsServer {
    fn new(listener: Option<Listener>, router: Router) -> Self {
        Self {
            listener,
            router,
            tasks: tokio::task::JoinSet::new(),
            handshakes: Arc::new(tokio::sync::Semaphore::new(64)),
            retire: CancellationToken::new(),
            renewal: tokio::time::interval(Duration::from_secs(24 * 3600)),
        }
    }

    fn retire_connections(&mut self) {
        self.retire.cancel();
        self.retire = CancellationToken::new();
    }

    async fn drain(mut self) -> Result<(), String> {
        self.listener = None;
        self.retire.cancel();
        while let Some(result) = self.tasks.join_next().await {
            result.map_err(|e| format!("HTTPS connection task: {e}"))?;
        }
        Ok(())
    }

    async fn step(&mut self) -> Result<(), String> {
        let incoming = async {
            let Some(listener) = &mut self.listener else {
                return std::future::pending().await;
            };
            let permit = self
                .handshakes
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| e.to_string())?;
            let stream = futures::future::poll_fn(|cx| {
                std::pin::Pin::new(&mut listener.incoming).poll_accept(cx)
            })
            .await
            .ok_or("HTTPS listener closed")?
            .map_err(|e| format!("accept HTTPS: {e}"))?;
            Ok::<_, String>((stream, permit, listener.acceptor.clone()))
        };
        let (stream, permit, acceptor) = tokio::select! {
            biased;
            _ = self.renewal.tick() => {
                if let Some(listener) = &mut self.listener {
                    if let Err(error) = listener.renew(crate::host::clock::now_ms()).await {
                        tracing::error!("HTTPS renewal: {error}");
                    }
                }
                return Ok(());
            }
            Some(result) = self.tasks.join_next(), if !self.tasks.is_empty() => return result.map_err(|e|format!("HTTPS connection task: {e}")),
            result = incoming => result?,
        };
        let peer = stream.remote_addr();
        let service = Extension(ConnectInfo(peer)).layer(self.router.clone());
        let retire = self.retire.clone();
        self.tasks.spawn(async move {
            let result = tokio::select! {
                _ = retire.cancelled() => return,
                result = tokio::time::timeout(Duration::from_secs(10),acceptor.accept(stream)) => result,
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
