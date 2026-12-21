use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use hyper::server::conn::{AddrStream, Http};
use hyper::service::service_fn;
use tower::ServiceExt;

use crate::host::auth_tokens::{
    browser_origin::{verify_browser_same_origin, ListenerAddr, TrustedTransport},
    origin_is_trusted_ide_webview,
};
use refact_lsp::http::multiuser::has_forwarding_headers;
use super::{local_mdns_browser_host, LOOPBACK};

#[derive(Clone)]
pub(super) struct Plain {
    local: Option<Router>,
    redirect: Option<std::sync::Arc<str>>,
}

impl Plain {
    pub fn new(local: Option<Router>, lan: bool) -> Self {
        Self {
            local,
            redirect: lan.then(|| local_mdns_browser_host().into()),
        }
    }

    pub fn local_for(&self, peer: SocketAddr, addr: SocketAddr) -> Option<&Router> {
        let ip = addr.ip().to_canonical();
        self.local.as_ref().filter(|_| {
            peer.ip().to_canonical().is_loopback()
                && (ip == LOOPBACK || ip == std::net::Ipv6Addr::LOCALHOST)
        })
    }

    async fn dispatch(
        self,
        peer: SocketAddr,
        addr: SocketAddr,
        mut req: Request<Body>,
    ) -> Result<Response, std::convert::Infallible> {
        if let Some(local) = self
            .local_for(peer, addr)
            .filter(|_| local_request(&mut req, addr))
        {
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
            req.extensions_mut().insert(ListenerAddr(addr));
            return local.clone().oneshot(req).await;
        }
        Ok(redirect(&req, self.redirect.as_deref(), addr))
    }

    pub async fn serve(
        self,
        stream: AddrStream,
        permit: tokio::sync::OwnedSemaphorePermit,
        shutdown: tokio_util::sync::CancellationToken,
        retire: tokio_util::sync::CancellationToken,
    ) {
        let peer = stream.remote_addr();
        let addr = stream.local_addr();
        let loopback = self.local_for(peer, addr).is_some();
        let service = service_fn(move |req| self.clone().dispatch(peer, addr, req));
        let mut http = Http::new();
        if loopback {
            drop(permit);
            let connection = http.serve_connection(stream, service);
            tokio::pin!(connection);
            tokio::select! {
                _ = shutdown.cancelled() => {
                    connection.as_mut().graceful_shutdown();
                    let _ = tokio::time::timeout(Duration::from_secs(2), connection).await;
                }
                result = &mut connection => if let Err(e) = result { tracing::debug!("Local HTTP connection: {e}"); },
            }
        } else {
            http.http1_only(true)
                .http1_keep_alive(false)
                .max_buf_size(16384);
            let connection = http.serve_connection(stream, service);
            tokio::select! {
                _ = retire.cancelled() => (),
                _ = tokio::time::timeout(Duration::from_secs(5), connection) => (),
            }
        }
    }
}

fn matches_host(host: &str, name: &str, port: u16) -> bool {
    (port == 80 && host.eq_ignore_ascii_case(name))
        || host.eq_ignore_ascii_case(&format!("{name}:{port}"))
}

fn ip_host(addr: SocketAddr) -> String {
    match addr.ip().to_canonical() {
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

fn local_request(req: &mut Request<Body>, addr: SocketAddr) -> bool {
    let headers = req.headers();
    if has_forwarding_headers(headers)
        || headers.get_all(header::HOST).iter().count() > 1
        || req.uri().scheme_str().is_some_and(|s| s != "http")
    {
        return false;
    }
    let authority = req.uri().authority().map(|a| a.as_str());
    let host = match headers.get(header::HOST) {
        Some(value) => value.to_str().ok(),
        None => authority,
    };
    let Some(host) = host else {
        return false;
    };
    if authority.is_some_and(|a| !a.eq_ignore_ascii_case(host))
        || !(matches_host(host, "localhost", addr.port())
            || matches_host(host, &ip_host(addr), addr.port()))
    {
        return false;
    }
    if !headers.contains_key(header::HOST) {
        let Ok(host) = HeaderValue::from_str(host) else {
            return false;
        };
        req.headers_mut().insert(header::HOST, host);
    }
    let mut origins = req.headers().get_all(header::ORIGIN).iter();
    match origins.next() {
        None => true,
        Some(origin) => {
            origins.next().is_none()
                && (origin.to_str().is_ok_and(origin_is_trusted_ide_webview)
                    || verify_browser_same_origin(req.headers(), TrustedTransport::Http).is_ok())
        }
    }
}

fn redirect(req: &Request<Body>, target: Option<&str>, addr: SocketAddr) -> Response {
    let headers = req.headers();
    let Some(target) = target else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let ip = addr.ip().to_canonical();
    let valid_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| {
            matches_host(host, target, addr.port())
                || (!ip.is_loopback()
                    && !ip.is_unspecified()
                    && matches_host(host, &ip_host(addr), addr.port()))
        });
    if !matches!(*req.method(), Method::GET | Method::HEAD)
        || !matches!(req.uri().path(), "/" | "/index.html")
        || req.uri().authority().is_some()
        || req.uri().scheme().is_some()
        || !matches!(req.uri().query(), None | Some("owner"))
        || headers.get_all(header::HOST).iter().count() != 1
        || !valid_host
        || headers
            .keys()
            .any(|h| h.as_str().starts_with("x-refact-") || h == "x-api-key")
        || has_forwarding_headers(headers)
        || [
            header::AUTHORIZATION,
            header::PROXY_AUTHORIZATION,
            header::COOKIE,
            header::TRANSFER_ENCODING,
            header::UPGRADE,
        ]
        .iter()
        .any(|h| headers.contains_key(h))
        || headers
            .get_all(header::CONTENT_LENGTH)
            .iter()
            .any(|v| v != "0")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let location = format!("https://{target}:{}{}", addr.port(), req.uri());
    (
        StatusCode::TEMPORARY_REDIRECT,
        [
            (header::LOCATION, location.as_str()),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::any;

    #[tokio::test]
    async fn plaintext_api_requires_both_socket_endpoints_and_a_local_authority() {
        let app = Router::new().fallback(any(|| async { StatusCode::NO_CONTENT }));
        let plain = Plain::new(Some(app), true);
        let local = SocketAddr::new(LOOPBACK, 8001);
        let peer = SocketAddr::new(LOOPBACK, 32123);
        let lan = "192.0.2.7:8001".parse().unwrap();
        let send = |from, to, request: axum::http::request::Builder| {
            plain
                .clone()
                .dispatch(from, to, request.body(Body::empty()).unwrap())
        };
        for host in ["localhost:8001", "[::1]:8001"] {
            let ipv6 = "[::1]:8001".parse().unwrap();
            let req = Request::get("/v1/ping").header("host", host);
            assert_eq!(send(ipv6, ipv6, req).await.unwrap().status(), 204);
        }
        let api = || Request::post("/v1/event-bus/control").header("host", "127.0.0.1:8001");
        assert_eq!(send(peer, local, api()).await.unwrap().status(), 204);
        for (from, to) in [(lan, local), (peer, lan), (lan, lan)] {
            assert_eq!(
                send(from, to, api().header("origin", "vscode-webview://test"))
                    .await
                    .unwrap()
                    .status(),
                403
            );
        }
        for request in [
            api().header("via", "proxy"),
            api().header("host", "localhost:8001"),
            api().header("origin", "https://foreign.example"),
            Request::get("/v1/ping").header("host", "127.0.0.1:8002"),
            Request::get("http://evil.invalid/").header("host", "localhost:8001"),
            Request::get("https://127.0.0.1:8001/v1/ping"),
        ] {
            assert_eq!(send(peer, local, request).await.unwrap().status(), 403);
        }
    }

    #[test]
    fn redirects_normalize_the_http_default_port_but_keep_the_https_port() {
        for (socket, host) in [
            ("192.0.2.10:80", "host.local"),
            ("192.0.2.10:80", "HOST.LOCAL:80"),
            ("192.0.2.10:80", "192.0.2.10"),
            ("[::ffff:192.0.2.10]:80", "192.0.2.10:80"),
            ("[2001:db8::1]:80", "[2001:db8::1]"),
        ] {
            let req = Request::get("/")
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            let response = redirect(&req, Some("host.local"), socket.parse().unwrap());
            assert_eq!(response.status(), 307);
            assert_eq!(
                response.headers()[header::LOCATION],
                "https://host.local:80/"
            );
        }
    }

    #[tokio::test]
    async fn lan_only_redirects_plain_browser_bookmarks_to_the_advertised_origin() {
        let local = "192.0.2.10:8001".parse().unwrap();
        let peer = "192.0.2.11:9001".parse().unwrap();
        let plain = Plain::new(
            Some(Router::new().fallback(any(|| async { StatusCode::NO_CONTENT }))),
            true,
        );
        let host = format!("{}:8001", local_mdns_browser_host());
        let get = |path: &str| Request::get(path).header("host", &host);
        let send = |req: axum::http::request::Builder| {
            plain
                .clone()
                .dispatch(peer, local, req.body(Body::empty()).unwrap())
        };
        let legacy = send(Request::head("/").header("host", "192.0.2.10:8001"))
            .await
            .unwrap();
        assert_eq!(legacy.status(), 307);
        assert_eq!(
            legacy.headers()[header::LOCATION],
            format!("https://{host}/")
        );
        for path in ["/", "/index.html", "/?owner"] {
            let response = send(get(path)).await.unwrap();
            assert_eq!(response.status(), 307);
            assert_eq!(
                response.headers()[header::LOCATION],
                format!("https://{host}{path}")
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
        for request in [
            get("/_refact/network"),
            get("/_refact/pair"),
            get("/v1/ping"),
            get("/refact-ca.crt"),
            get("/?token=sensitive"),
            get("//evil.invalid/"),
            get("http://example.org/"),
            get("/").header("authorization", "Basic fixture"),
            get("/").header("cookie", "fixture=1"),
            get("/").header("x-refact-worker-forward", "fixture"),
            get("/").header("x-api-key", "fixture"),
            get("/").header("proxy-authorization", "Basic fixture"),
            get("/").header("upgrade", "websocket"),
            get("/").header("host", &host),
            get("/").header("x-forwarded-host", "foreign.invalid"),
            get("/").header("content-length", "42"),
            Request::post("/").header("host", &host),
            Request::get("/").header("host", "192.0.2.11:8001"),
            Request::get("/").header("host", "192.0.2.10"),
            Request::get("/").header("host", "192.0.2.10:8002"),
            Request::get("/").header("host", "foreign.invalid:8001"),
            Request::get("/").header("host", "localhost:8001"),
        ] {
            let response = send(request).await.unwrap();
            assert_eq!(response.status(), 403);
            assert!(!response.headers().contains_key(header::LOCATION));
        }
    }
}
