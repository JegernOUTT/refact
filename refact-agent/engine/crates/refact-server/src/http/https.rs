mod certificate;
#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Router};
use futures::{stream, FutureExt, StreamExt};
use hyper::server::accept::{from_stream, Accept};
use hyper::server::conn::{AddrIncoming, AddrStream};
use hyper::service::make_service_fn;
use hyper::Server;
use serde::{Deserialize, Serialize};
use tokio_rustls::{server::TlsStream, TlsAcceptor};
use tower::Layer;

use crate::app_state::AppState;
use crate::host::auth_tokens::browser_origin::{
    verify_browser_same_origin, ListenerAddr, TrustedTransport,
};
use super::{gui_public_origin_candidates, local_mdns_browser_host, GuiPublicOriginCandidates};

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
            enabled: false,
            port: 8443,
            certificate: Certificate::Auto,
            bound_port: None,
        }
    }
}

impl HttpsConfig {
    pub fn http_ip(self, public_ip: IpAddr) -> IpAddr {
        if self.enabled {
            IpAddr::from([127, 0, 0, 1])
        } else {
            public_ip
        }
    }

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
            return gui_public_origin_candidates(http_port);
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
        if !self.enabled {
            return Ok(None);
        }
        self.validate_bind(ip)?;
        let addr = SocketAddr::new(ip, self.port);
        let incoming =
            AddrIncoming::bind(&addr).map_err(|e| format!("bind HTTPS at {addr}: {e}"))?;
        let dir = config_dir.join("tls");
        let hostname = local_mdns_browser_host();
        let generate_password = standalone.is_some();
        let (acceptor, ca, password) = tokio::task::spawn_blocking(move || {
            certificate::load(&dir, &hostname, generate_password)
                .map_err(|e| format!("initialize HTTPS in {}: {e}", dir.display()))
        })
        .await
        .map_err(|e| format!("HTTPS initialization task: {e}"))??;
        self.bound_port = Some(incoming.local_addr().port());
        tracing::info!("HTTPS listening on {}", incoming.local_addr());
        Ok(Some(Listener {
            incoming,
            acceptor,
            ca,
            owner: standalone.zip(password),
        }))
    }
}

pub struct Listener {
    incoming: AddrIncoming,
    acceptor: TlsAcceptor,
    ca: Bytes,
    owner: Option<(AppState, Arc<str>)>,
}

fn with_ca(router: Router, ca: Bytes) -> Router {
    router.route(
        "/refact-ca.crt",
        get(move || async move {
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
        }),
    )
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
    // This is also the TLS boundary for session cookies issued by HTTP workers.
    for (name, value) in response.headers_mut() {
        if name == header::SET_COOKIE {
            let mut bytes = value.as_bytes().to_vec();
            bytes.extend_from_slice(b"; Secure");
            *value =
                HeaderValue::from_bytes(&bytes).expect("appending a constant cookie attribute");
            value.set_sensitive(true);
        }
    }
    response
}

impl Listener {
    async fn serve(self, mut router: Router, stop: impl Future<Output = ()>) -> Result<(), String> {
        if let Some(owner) = self.owner {
            router = router.layer(middleware::from_fn_with_state(
                owner,
                refact_lsp::http::multiuser::standalone_https,
            ));
        }
        let router = with_ca(router, self.ca)
            .layer(middleware::from_fn(tls_boundary))
            .layer(Extension(ListenerAddr(self.incoming.local_addr())));
        let mut incoming = self.incoming;
        let acceptor = self.acceptor;
        let connections =
            stream::poll_fn(move |cx| std::pin::Pin::new(&mut incoming).poll_accept(cx))
                .map(move |result| {
                    let acceptor = acceptor.clone();
                    async move {
                        let stream = match result {
                            Ok(stream) => stream,
                            Err(e) => return Some(Err(e)),
                        };
                        match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream))
                            .await
                        {
                            Ok(Ok(tls)) => Some(Ok(tls)),
                            Ok(Err(e)) => {
                                tracing::debug!("TLS handshake failed: {e}");
                                None
                            }
                            Err(_) => {
                                tracing::debug!("TLS handshake timed out");
                                None
                            }
                        }
                    }
                })
                .buffer_unordered(64)
                .filter_map(futures::future::ready);
        let services = make_service_fn(move |tls: &TlsStream<AddrStream>| {
            let peer = tls.get_ref().0.remote_addr();
            let service = Extension(ConnectInfo(peer)).layer(router.clone());
            async move { Ok::<_, Infallible>(service) }
        });
        Server::builder(from_stream(Box::pin(connections)))
            .serve(services)
            .with_graceful_shutdown(stop)
            .await
            .map_err(|e| format!("HTTPS server error: {e}"))
    }
}

pub async fn serve(
    http: hyper::server::Builder<AddrIncoming>,
    https: Option<Listener>,
    router: Router,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let stop = stop.boxed().shared();
    let local = match &https {
        Some(listener) => with_ca(router.clone(), listener.ca.clone())
            .layer(Extension(ListenerAddr(http.local_addr()))),
        None => router.clone(),
    };
    let http = http
        .serve(local.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(stop.clone())
        .map(|result| result.map_err(|e| format!("HTTP server error: {e}")));
    if let Some(https) = https {
        tokio::try_join!(http, https.serve(router, stop))?;
    } else {
        http.await?;
    }
    Ok(())
}
