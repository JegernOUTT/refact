use std::sync::Arc;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::future::Future;

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use hyper::server::conn::AddrIncoming;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Mutex};
use futures::FutureExt;

use crate::app_state::AppState;
use crate::host::auth_tokens::browser_origin::{
    verify_browser_same_origin, ListenerAddr, TrustedTransport,
};
use crate::host::worker_forward::WORKER_FORWARD_HEADER;
use refact_lsp::http::multiuser::has_forwarding_headers;
use super::{
    ca_response, pairing::Pairing, standalone::Plain, tls_boundary, Credentials, HttpsConfig,
    Sockets, TlsServer, LOOPBACK,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkSettings {
    pub https: HttpsConfig,
    pub ip: IpAddr,
    pub mdns: bool,
}

impl NetworkSettings {
    pub fn new(https: HttpsConfig, ip: IpAddr, advertise: Option<bool>) -> Self {
        let ip = if https.enabled { ip } else { LOOPBACK };
        Self {
            https,
            ip,
            mdns: !ip.is_loopback() && advertise.unwrap_or(true),
        }
    }
    fn origin(self, port: u16) -> Option<String> {
        self.https
            .enabled
            .then(|| self.https.browser_origin(self.ip, port))
    }
}

#[derive(Clone)]
pub struct Network {
    active: Arc<RwLock<NetworkSettings>>,
    serial: Arc<Mutex<()>>,
}

impl Network {
    pub fn settings(&self) -> NetworkSettings {
        *self.active.read()
    }
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.serial.lock().await
    }
}

pub trait NetworkHost: Send + Sync {
    type Advertisement: Send;
    fn pairing_dir(&self, dir: &Path) -> PathBuf {
        dir.join("tls")
    }
    fn validate(&self, next: NetworkSettings) -> Result<(), String>;
    fn advertise(&self, next: NetworkSettings) -> Option<Self::Advertisement>;
    fn save(&self, next: NetworkSettings) -> impl Future<Output = Result<(), String>> + Send;
    fn published(&self) -> impl Future<Output = Result<(), String>> + Send;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "action", rename_all = "lowercase")]
enum Action {
    Configure {
        enabled: bool,
        remote: bool,
        mdns: bool,
    },
    Discovery {
        mdns: bool,
    },
    Pair {},
    Approve {
        id: String,
        code: String,
    },
    Reject {
        id: String,
    },
    Revoke {
        id: String,
    },
}

struct Command {
    action: Option<Action>,
    reply: oneshot::Sender<Result<Value, String>>,
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

pub fn direct_host<B>(request: &Request<B>) -> bool {
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return false;
    };
    let Some(ListenerAddr(addr)) = request.extensions().get::<ListenerAddr>() else {
        return false;
    };
    let headers = request.headers();
    let transport = TrustedTransport::of(request);
    let Some(host) = single(headers, "host") else {
        return false;
    };
    let local_host = ["localhost", "127.0.0.1", "[::1]"].iter().any(|h| {
        host.eq_ignore_ascii_case(&format!("{h}:{}", addr.port()))
            || (host.eq_ignore_ascii_case(h)
                && matches!(
                    (transport, addr.port()),
                    (TrustedTransport::Http, 80) | (TrustedTransport::Https, 443)
                ))
    });
    peer.ip().to_canonical().is_loopback()
        && local_host
        && !has_forwarding_headers(headers)
        && request.uri().authority().is_none_or(|a| a.as_str() == host)
        && request
            .uri()
            .scheme_str()
            .is_none_or(|s| s == transport.scheme())
        && request.uri().query().is_none()
        && ![
            WORKER_FORWARD_HEADER,
            "x-refact-multiuser-caller",
            "x-refact-project-id",
            "x-refact-workspace-caller",
        ]
        .iter()
        .any(|k| headers.contains_key(*k))
        && (!headers.contains_key(header::ORIGIN)
            || verify_browser_same_origin(headers, transport).is_ok())
        && (!headers.contains_key("sec-fetch-site")
            || (single(headers, "sec-fetch-site") == Some("same-origin")
                && (request.method() == Method::GET || headers.contains_key(header::ORIGIN))))
}

async fn boundary(request: Request<Body>, next: Next<Body>) -> Response {
    let allowed = direct_host(&request)
        && (request.method() == Method::GET
            || (request.method() == Method::POST
                && single(request.headers(), "x-refact-network") == Some("1")));
    let mut response = if allowed {
        next.run(request).await
    } else {
        error(
            StatusCode::FORBIDDEN,
            "Manage network access directly on the host",
        )
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

async fn dispatch(tx: mpsc::Sender<Command>, action: Option<Action>) -> Response {
    let (reply, rx) = oneshot::channel();
    if tx
        .try_send(Command {
            action,
            reply,
        })
        .is_err()
    {
        return error(StatusCode::SERVICE_UNAVAILABLE, "Network controller busy");
    }
    match rx.await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Network controller stopped",
        ),
    }
}

fn controls(tx: mpsc::Sender<Command>) -> Router {
    async fn status(State(tx): State<mpsc::Sender<Command>>) -> Response {
        dispatch(tx, None).await
    }
    async fn change(
        State(tx): State<mpsc::Sender<Command>>,
        headers: HeaderMap,
        body: Result<Bytes, axum::extract::rejection::BytesRejection>,
    ) -> Response {
        if !single(&headers, "content-type")
            .and_then(|s| s.split(';').next())
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
        {
            return error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Expected application/json",
            );
        }
        let Some(action) = body
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        else {
            return error(StatusCode::BAD_REQUEST, "Invalid network request");
        };
        dispatch(tx, Some(action)).await
    }
    Router::new()
        .route("/_refact/network", get(status).post(change))
        .layer(DefaultBodyLimit::max(1024))
        .layer(middleware::from_fn(boundary))
        .with_state(tx)
}

pub struct NetworkServer<H: NetworkHost> {
    host: H,
    network: Network,
    advertisement: Option<H::Advertisement>,
    port: u16,
    config_dir: PathBuf,
    app: Option<AppState>,
    pairing: Pairing,
    ca: Arc<RwLock<Option<Bytes>>>,
    api: Router,
    routes: Router,
    commands: mpsc::Receiver<Command>,
    tls: TlsServer,
    shared: bool,
}

impl<H: NetworkHost> NetworkServer<H> {
    pub async fn bind(
        host: H,
        mut settings: NetworkSettings,
        port: u16,
        dir: &Path,
        standalone: Option<AppState>,
        scope: &str,
        router: Router,
    ) -> Result<Self, String> {
        host.validate(settings)?;
        let shared = standalone.is_some() && port != 0 && settings.https.port == port;
        let sockets = if settings.https.enabled || shared {
            Some(Sockets::bind(
                SocketAddr::new(settings.ip, settings.https.port),
                shared,
            )?)
        } else {
            None
        };
        let credentials = if settings.https.enabled {
            let credentials = Credentials::load(dir, standalone.clone()).await?;
            settings.https.bound_port = sockets.as_ref().map(|s| s.main.local_addr().port());
            Some(credentials)
        } else {
            None
        };
        let pairing = Pairing::new(host.pairing_dir(dir), scope);
        let advertisement = settings.mdns.then(|| host.advertise(settings)).flatten();
        settings.mdns = advertisement.is_some();
        let network = Network {
            active: Arc::new(RwLock::new(settings)),
            serial: Arc::default(),
        };
        let ca = Arc::new(RwLock::new(credentials.as_ref().map(|c| c.ca.clone())));
        let (tx, commands) = mpsc::channel(16);
        let cert = ca.clone();
        let api = controls(tx).route(
            "/refact-ca.crt",
            get(move || async move {
                cert.read()
                    .clone()
                    .map_or_else(|| StatusCode::NOT_FOUND.into_response(), ca_response)
            }),
        );
        let current = network.clone();
        let routes = router.layer(middleware::from_fn(
            move |mut req: Request<Body>, next: Next<Body>| {
                let settings = current.settings();
                req.extensions_mut()
                    .insert(settings.https.candidates(settings.ip, port));
                next.run(req)
            },
        ));
        let mut server = Self {
            host,
            network,
            advertisement,
            port,
            config_dir: dir.to_owned(),
            app: standalone,
            pairing,
            ca,
            api,
            routes,
            commands,
            tls: TlsServer::new(sockets, credentials, Router::new()),
            shared,
        };
        server.update_router();
        Ok(server)
    }

    pub fn network(&self) -> Network {
        self.network.clone()
    }

    fn local_router(&self) -> Router {
        self.routes.clone().merge(self.api.clone())
    }

    fn update_router(&mut self) {
        let address = self.tls.sockets.as_ref().map(|s| s.main.local_addr());
        self.tls.plain = address.filter(|_| self.app.is_some()).map(|addr| {
            let local = self.shared.then(|| self.local_router());
            Plain::new(local, !addr.ip().is_loopback())
        });
        let mut router = self.routes.clone();
        if let (Some(credentials), Some(addr)) = (&self.tls.credentials, address) {
            tracing::info!("HTTPS listening on {addr}");
            if let Some(owner) = &credentials.owner {
                router = router.layer(middleware::from_fn_with_state(
                    owner.clone(),
                    refact_lsp::http::multiuser::standalone_https,
                ));
            }
            router = self
                .pairing
                .wrap(router)
                .merge(self.api.clone())
                .layer(middleware::from_fn(tls_boundary))
                .layer(Extension(ListenerAddr(addr)));
        }
        self.tls.router = router;
    }

    async fn handle(&mut self, action: Option<Action>) -> Result<Value, String> {
        let settings = self.network.settings();
        match action {
            Some(Action::Pair {}) => {
                if settings.ip.is_loopback() {
                    return Err("Enable remote HTTPS before pairing".into());
                }
                return self
                    .pairing
                    .invite(&settings.https.mdns_origin(self.port))
                    .await;
            }
            Some(Action::Approve {
                id,
                code,
            }) => self.pairing.decide(&id, Some(&code)).await?,
            Some(Action::Reject {
                id,
            }) => self.pairing.decide(&id, None).await?,
            Some(Action::Revoke {
                id,
            }) => self.pairing.revoke(&id).await?,
            Some(
                Action::Configure {
                    ..
                }
                | Action::Discovery {
                    ..
                },
            ) => unreachable!(),
            None => (),
        }
        let (devices, pending) = self.pairing.snapshot().await?;
        let url = settings.origin(self.port);
        let local_url = format!("http://127.0.0.1:{}", self.port);
        let fingerprint = self
            .ca
            .read()
            .as_ref()
            .map(|ca| hex::encode(Sha256::digest(ca)));
        Ok(
            json!({"kind": if self.app.is_some(){"standalone"}else{"daemon"},"enabled":settings.https.enabled,
             "remote":!settings.ip.is_loopback(),"mdns":settings.mdns,"url":url,"local_url":local_url,
             "ca_url":url.as_ref().map(|_|format!("{local_url}/refact-ca.crt")),"fingerprint":fingerprint,
             "expires_at_ms":self.tls.credentials.as_ref().map(|c|c.expires_at_ms),"devices":devices,"pending":pending}),
        )
    }

    fn rollback(&mut self, previous: Option<SocketAddr>, error: String) -> ChangeError {
        self.tls.sockets = None;
        if let Some(addr) = previous {
            match Sockets::bind(addr, self.shared) {
                Ok(sockets) => self.tls.sockets = Some(sockets),
                Err(restore) => {
                    return ChangeError::Fatal(format!("{error}; restore failed: {restore}"))
                }
            }
        }
        ChangeError::Reject(error)
    }

    async fn configure(
        &mut self,
        enabled: bool,
        remote: bool,
        mdns: bool,
    ) -> Result<(), ChangeError> {
        let network = self.network.clone();
        let _guard = network.lock().await;
        let previous = network.settings();
        if (remote && !enabled) || (mdns && !remote) {
            return Err(ChangeError::Reject(
                "Remote access requires HTTPS; discovery requires remote access".into(),
            ));
        }
        let mut next = previous;
        next.https.enabled = enabled;
        next.mdns = mdns;
        next.ip = match (remote, previous.ip.is_loopback()) {
            (true, true) => IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            (false, false) => LOOPBACK,
            _ => previous.ip,
        };
        self.host.validate(next).map_err(ChangeError::Reject)?;
        let switching = previous.https.enabled != enabled || previous.ip != next.ip;
        let new_credentials = if enabled && !previous.https.enabled {
            Some(
                Credentials::load(&self.config_dir, self.app.clone())
                    .await
                    .map_err(ChangeError::Reject)?,
            )
        } else {
            None
        };
        let old_addr = self.tls.sockets.as_ref().map(|s| s.main.local_addr());
        let desired = (enabled || self.shared).then(|| {
            SocketAddr::new(
                next.ip,
                old_addr.map_or(next.https.port, |addr| addr.port()),
            )
        });
        let rebind = switching && desired != old_addr;
        if rebind {
            self.tls.sockets = None;
            if let Some(addr) = desired {
                let bound = match Sockets::bind(addr, self.shared) {
                    Err(_) if next.https.port == 0 && addr.port() != 0 => {
                        Sockets::bind(SocketAddr::new(next.ip, 0), self.shared)
                    }
                    other => other,
                };
                match bound {
                    Ok(sockets) => self.tls.sockets = Some(sockets),
                    Err(error) => return Err(self.rollback(old_addr, error)),
                }
            }
        }
        next.https.bound_port = self
            .tls
            .sockets
            .as_ref()
            .filter(|_| enabled)
            .map(|s| s.main.local_addr().port());
        if let Err(error) = self.host.save(next).await {
            return Err(if rebind {
                self.rollback(old_addr, error)
            } else {
                ChangeError::Reject(error)
            });
        }
        if switching {
            self.tls.retire_connections();
            if enabled != previous.https.enabled {
                self.tls.credentials = new_credentials;
                *self.ca.write() = self.tls.credentials.as_ref().map(|c| c.ca.clone());
            }
            self.update_router();
        }
        if switching || next.mdns != previous.mdns {
            self.advertisement = None;
            if next.mdns {
                self.advertisement = self.host.advertise(next);
            }
            next.mdns = self.advertisement.is_some();
        }
        *network.active.write() = next;
        if switching {
            self.pairing.cancel_pending().await;
        }
        self.host.published().await.map_err(ChangeError::Fatal)?;
        Ok(())
    }

    async fn execute(&mut self, action: Option<Action>) -> Result<Result<Value, String>, String> {
        let change = match action {
            Some(Action::Configure {
                enabled,
                remote,
                mdns,
            }) => self.configure(enabled, remote, mdns).await,
            Some(Action::Discovery {
                mdns,
            }) => {
                if self.network.settings().ip.is_loopback() {
                    return Ok(Err("Remote access is off. Refresh network settings.".into()));
                }
                self.configure(true, true, mdns).await
            }
            other => return Ok(self.handle(other).await),
        };
        match change {
            Ok(()) => Ok(self.handle(None).await),
            Err(ChangeError::Reject(error)) => Ok(Err(error)),
            Err(ChangeError::Fatal(error)) => Err(error),
        }
    }

    pub async fn serve(
        self,
        http: hyper::server::Builder<AddrIncoming>,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), String> {
        let local = self
            .local_router()
            .layer(Extension(ListenerAddr(http.local_addr())));
        let stop = stop.boxed().shared();
        let http = http
            .serve(local.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(stop.clone())
            .map(|r| r.map_err(|e| format!("HTTP server error: {e}")));
        tokio::try_join!(http, self.serve_listeners(stop))?;
        Ok(())
    }

    pub(in crate::http) async fn serve_listeners(
        mut self,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<(), String> {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                _ = &mut stop => break,
                result = self.tls.step() => result?,
                Some(Command { action,reply }) = self.commands.recv() => {
                    if !reply.is_closed() {
                        let _ = reply.send(self.execute(action).await?);
                    }
                }
            }
        }
        self.commands.close();
        drop(self.commands);
        self.tls.drain().await
    }
}

enum ChangeError {
    Reject(String),
    Fatal(String),
}

pub fn standalone_control_port(root: &Path) -> Result<Option<u16>, String> {
    use crate::host::{lock, paths};
    let roots = lock::normalize_workspace_roots(&paths::cache_root(), &[root.to_owned()]);
    let [root] = roots.as_slice() else {
        return Err("Cannot identify the current workspace".into());
    };
    let Some(conflict) = lock::probe_workspace_lease(root) else {
        return Ok(None);
    };
    let owner = conflict
        .holder
        .ok_or("Cannot verify the current workspace lease")?;
    match owner.command.as_str() {
        "refact worker" => Ok(None),
        "refact-lsp" if owner.http_port != 0 => Ok(Some(owner.http_port)),
        _ => Err("Cannot identify this workspace's local port; use --daemon or --port".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    struct Host;
    impl NetworkHost for Host {
        type Advertisement = ();
        fn validate(&self, _: NetworkSettings) -> Result<(), String> {
            Ok(())
        }
        fn advertise(&self, _: NetworkSettings) -> Option<()> {
            Some(())
        }
        async fn save(&self, _: NetworkSettings) -> Result<(), String> {
            Ok(())
        }
        async fn published(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn failed_rebind_or_save_restores_previous_listener_and_settings() {
        for fail_save in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
            let occupied = std::net::TcpListener::bind((LOOPBACK, 0)).unwrap();
            let port = occupied.local_addr().unwrap().port();
            let config = HttpsConfig {
                port,
                ..Default::default()
            };
            let host = crate::http::StandaloneHost {
                path: dir.path().join("missing/settings.yaml"),
                app_id: "test".to_string(),
                port,
                startup: Default::default(),
            };
            let app = if fail_save {
                drop(occupied);
                Some(
                    AppState::from_gcx(
                        crate::global_context::tests::make_test_gcx_with_dirs(
                            dir.path().join("cache"),
                            dir.path().join("config"),
                        )
                        .await,
                    )
                    .await,
                )
            } else {
                None
            };
            let mut server = NetworkServer::bind(
                host,
                NetworkSettings::new(config, ipv6, None),
                port,
                dir.path(),
                app,
                "rollback",
                Router::new(),
            )
            .await
            .unwrap();
            server.network.active.write().ip = IpAddr::from([192, 0, 2, 1]);
            let before = server.network.settings();
            let original = server.tls.retire.clone();
            let Err(ChangeError::Reject(reason)) = server.configure(true, false, false).await
            else {
                panic!("change should be rejected without stopping the previous listener")
            };
            let expected = if fail_save {
                "save network settings"
            } else {
                "bind HTTPS"
            };
            assert!(reason.contains(expected), "{reason}");
            assert!(!original.is_cancelled());
            assert_eq!(before, server.network.settings());
            let sockets = server.tls.sockets.as_ref().unwrap();
            assert_eq!(sockets.main.local_addr(), SocketAddr::new(ipv6, port));
            assert_eq!(sockets.local.is_some(), fail_save);
            let ca = server.ca.read().clone().unwrap();
            let client = reqwest::Client::builder()
                .no_proxy()
                .tls_certs_only([reqwest::Certificate::from_der(&ca).unwrap()])
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap();
            let get = client
                .get(format!("https://[::1]:{port}/refact-ca.crt"))
                .send();
            tokio::pin!(get);
            let response = loop {
                tokio::select! {
                    result = &mut get => break result.unwrap(),
                    result = server.tls.step() => result.unwrap(),
                }
            };
            assert_eq!(response.bytes().await.unwrap(), ca);
            server.tls.drain().await.unwrap();
        }
    }

    #[tokio::test]
    async fn discovery_only_change_preserves_one_time_invitation_and_disabling_invalidates_it() {
        let dir = tempfile::tempdir().unwrap();
        let settings = NetworkSettings::new(HttpsConfig::default(), LOOPBACK, None);
        let mut server = NetworkServer::bind(
            Host,
            settings,
            8488,
            dir.path(),
            None,
            "fixture",
            Router::new(),
        )
        .await
        .unwrap();
        // Exercise discovery with a synthetic LAN address, never a public socket or real multicast.
        server.network.active.write().ip = IpAddr::from([192, 0, 2, 1]);
        let pair = || Some(Action::Pair {});
        let invite = server.execute(pair()).await.unwrap().unwrap();
        let url = url::Url::parse(invite["url"].as_str().unwrap()).unwrap();
        let claim = |token: &str| {
            Request::post("/_refact/pair/claim")
                .header(
                    "host",
                    &url[url::Position::BeforeHost..url::Position::AfterPort],
                )
                .header("origin", url.origin().ascii_serialization())
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"token":token,"name":"Phone"}).to_string(),
                ))
                .unwrap()
        };
        let router = server.tls.router.clone();
        let changed = server
            .execute(Some(Action::Discovery {
                mdns: true,
            }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(changed["mdns"], true);
        assert_eq!(
            router
                .clone()
                .oneshot(claim(url.fragment().unwrap()))
                .await
                .unwrap()
                .status(),
            200
        );
        let second = server.execute(pair()).await.unwrap().unwrap();
        let second = url::Url::parse(second["url"].as_str().unwrap()).unwrap();
        let off = server
            .execute(Some(Action::Configure {
                enabled: false,
                remote: false,
                mdns: false,
            }))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(off["pending"], json!([]));
        assert_eq!(
            router
                .oneshot(claim(second.fragment().unwrap()))
                .await
                .unwrap()
                .status(),
            403
        );
        assert!(server
            .execute(Some(Action::Discovery {
                mdns: false
            }))
            .await
            .unwrap()
            .is_err());
        assert!(!server.network.settings().https.enabled);
    }
}
