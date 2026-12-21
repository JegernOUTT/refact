//! The engine's HTTP server: binding, mDNS advertisement, graceful shutdown and the engine's
//! own routes (`routers::v1::routes`, registered with core's router by `crate::install()`).

use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use hyper::Server;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tracing::{error, info};

use crate::global_context::GlobalContext;
use crate::http::routers::make_refact_http_server;

pub mod https;
pub mod routers;

// Core keeps the router assembly and the helpers it shares with these handlers.
pub use refact_lsp::http::{handler_404, resolve_http_bind_addr, utils, GuiPublicOriginCandidates};

pub const MDNS_SERVICE_TYPE: &str = "_refact-lsp._tcp.local.";

fn is_candidate_lan_ipv4(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified())
}

fn is_likely_virtual_interface_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("docker")
        || name.starts_with("br-")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("tailscale")
        || name.starts_with("zt")
}

#[cfg(target_os = "windows")]
pub(crate) fn local_lan_ipv4_hosts() -> Vec<Ipv4Addr> {
    Vec::new()
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn local_lan_ipv4_hosts() -> Vec<Ipv4Addr> {
    let mut preferred = Vec::new();
    let mut fallback = Vec::new();
    for iface in pnet_datalink::interfaces() {
        if iface.is_loopback() || !iface.is_up() {
            continue;
        }
        let virtual_iface = is_likely_virtual_interface_name(&iface.name);
        for network in iface.ips {
            if let IpAddr::V4(ip) = network.ip() {
                if !is_candidate_lan_ipv4(ip) || preferred.contains(&ip) || fallback.contains(&ip) {
                    continue;
                }
                if virtual_iface {
                    fallback.push(ip);
                } else {
                    preferred.push(ip);
                }
            }
        }
    }
    preferred.extend(fallback);
    preferred
}

pub fn gui_public_origin_candidates(port: u16) -> GuiPublicOriginCandidates {
    let mut origins = Vec::new();
    for ip in local_lan_ipv4_hosts() {
        origins.push(format!("http://{ip}:{port}"));
    }
    let mdns_origin = format!("http://{}:{port}", local_mdns_browser_host());
    if !origins.contains(&mdns_origin) {
        origins.push(mdns_origin);
    }
    GuiPublicOriginCandidates {
        origins,
    }
}

pub fn local_mdns_host_name() -> String {
    let hostname = hostname::get()
        .ok()
        .and_then(|value| value.into_string().ok())
        .map(|value| sanitize_mdns_label(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "refact".to_string());
    format!("{hostname}.local.")
}

pub fn local_mdns_browser_host() -> String {
    local_mdns_host_name().trim_end_matches('.').to_string()
}

fn sanitize_mdns_label(value: &str) -> String {
    value
        .chars()
        .take(63)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

struct MdnsRegistration {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Drop for MdnsRegistration {
    fn drop(&mut self) {
        if let Err(error) = self.daemon.unregister(&self.fullname) {
            tracing::warn!(
                "failed to unregister mDNS service {}: {}",
                self.fullname,
                error
            );
        }
        if let Err(error) = self.daemon.shutdown() {
            tracing::warn!("failed to shutdown mDNS daemon: {}", error);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdnsConfig {
    pub enabled: Option<bool>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct StandaloneConfig {
    bind: Option<IpAddr>,
    https: https::HttpsConfig,
    mdns: MdnsConfig,
}

impl StandaloneConfig {
    async fn load(gcx: &GlobalContext) -> Result<Self, String> {
        if !is_standalone(&gcx.cmdline) {
            let mut disabled = Self::default();
            disabled.https.enabled = false;
            return Ok(disabled);
        }
        let path = gcx.config_dir.join("server.yaml");
        match tokio::fs::read_to_string(&path).await {
            Ok(data) => {
                serde_yaml::from_str(&data).map_err(|e| format!("parse {}: {e}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }
}

fn is_standalone(cmdline: &crate::global_context::CommandLine) -> bool {
    cmdline.daemon_endpoint.is_empty() && cmdline.project_id.is_empty()
}

pub(crate) fn requested(cmdline: &crate::global_context::CommandLine) -> bool {
    cmdline.local_http_port() != 0 || (cmdline.http_host.is_some() && is_standalone(cmdline))
}

fn mdns_service_info(
    https: https::HttpsConfig,
    port: u16,
    app_searchable_id: String,
) -> mdns_sd::Result<ServiceInfo> {
    let host_name = local_mdns_host_name();
    let instance_name = format!(
        "Refact on {:.46}:{}",
        host_name.trim_end_matches(".local."),
        https.public_port(port)
    );
    let mut properties = HashMap::new();
    properties.insert("app".to_string(), "refact".to_string());
    properties.insert("path".to_string(), "/".to_string());
    properties.insert("id".to_string(), app_searchable_id);
    properties.insert("scheme".to_string(), https.transport().scheme().to_string());
    if https.enabled {
        properties.insert("auth".to_string(), "required".to_string());
    }

    ServiceInfo::new(
        MDNS_SERVICE_TYPE,
        &instance_name,
        &host_name,
        "",
        https.public_port(port),
        Some(properties),
    )
}

fn start_mdns_advertisement(
    https: https::HttpsConfig,
    port: u16,
    app_searchable_id: String,
) -> Option<MdnsRegistration> {
    let daemon = match ServiceDaemon::new() {
        Ok(daemon) => daemon,
        Err(error) => {
            tracing::warn!("mDNS service daemon did not start: {}", error);
            return None;
        }
    };

    let service_info = match mdns_service_info(https, port, app_searchable_id) {
        Ok(service_info) => service_info.enable_addr_auto(),
        Err(error) => {
            tracing::warn!("mDNS service info was invalid: {}", error);
            let _ = daemon.shutdown();
            return None;
        }
    };
    let fullname = service_info.get_fullname().to_string();

    if let Err(error) = daemon.register(service_info) {
        tracing::warn!("failed to register mDNS service {}: {}", fullname, error);
        let _ = daemon.shutdown();
        return None;
    }

    info!(
        "mDNS advertising Refact GUI as {}/ ({fullname})",
        https.mdns_origin(port)
    );
    Some(MdnsRegistration {
        daemon,
        fullname,
    })
}

struct StandaloneHost {
    path: std::path::PathBuf,
    app_id: String,
    port: u16,
    startup: StandaloneConfig,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedNetwork {
    startup: StandaloneConfig,
    enabled: bool,
    ip: IpAddr,
    mdns: bool,
}

impl StandaloneHost {
    async fn settings(&self) -> Result<https::NetworkSettings, String> {
        let mut https = self.startup.https;
        let mut ip = self.startup.bind.unwrap_or(Ipv4Addr::LOCALHOST.into());
        let mut mdns = self.startup.mdns.enabled;
        match tokio::fs::read(&self.path).await {
            Ok(data) => {
                let saved: SavedNetwork = serde_yaml::from_slice(&data)
                    .map_err(|e| format!("parse {}: {e}", self.path.display()))?;
                if saved.startup == self.startup {
                    https.enabled = saved.enabled;
                    ip = saved.ip;
                    mdns = Some(saved.mdns);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("read {}: {e}", self.path.display())),
        }
        Ok(https::NetworkSettings::new(https, ip, mdns))
    }
}

impl https::NetworkHost for StandaloneHost {
    type Advertisement = MdnsRegistration;
    fn validate(&self, next: https::NetworkSettings) -> Result<(), String> {
        next.https.validate_bind(next.ip)
    }
    fn advertise(&self, next: https::NetworkSettings) -> Option<MdnsRegistration> {
        start_mdns_advertisement(next.https, self.port, self.app_id.clone())
    }
    async fn save(&self, next: https::NetworkSettings) -> Result<(), String> {
        let path = self.path.clone();
        let saved = SavedNetwork {
            startup: self.startup.clone(),
            enabled: next.https.enabled,
            ip: next.ip,
            mdns: next.mdns,
        };
        let yaml = serde_yaml::to_string(&saved).map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut temp = tempfile::NamedTempFile::new_in(
                path.parent().expect("network settings directory"),
            )?;
            temp.write_all(yaml.as_bytes())?;
            temp.as_file().sync_all()?;
            temp.persist(path)?;
            Ok(())
        })
        .await
        .map_err(|e| format!("network settings task: {e}"))?
        .map_err(|e| format!("save network settings: {e}"))
    }
    fn pairing_dir(&self, dir: &std::path::Path) -> std::path::PathBuf {
        let parent = self.path.parent().expect("network settings directory");
        if parent == dir {
            dir.join("tls")
        } else {
            parent.to_owned()
        }
    }
    async fn published(&self) -> Result<(), String> {
        Ok(())
    }
}

fn standalone_scope(gcx: &GlobalContext) -> String {
    use crate::host::lock::{workspace_lease_key, normalize_workspace_roots};
    let roots = normalize_workspace_roots(
        &gcx.cache_dir,
        &[std::path::PathBuf::from(&gcx.cmdline.workspace_folder)],
    );
    if !gcx.cmdline.workspace_folder.is_empty() {
        if let [root] = roots.as_slice() {
            return format!("standalone-{}", workspace_lease_key(root));
        }
    }
    format!("standalone-session-{}", uuid::Uuid::new_v4().simple())
}

fn bind_local(
    port: u16,
) -> Result<hyper::server::Builder<hyper::server::conn::AddrIncoming>, String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    Server::try_bind(&addr).map_err(|e| {
        let _ = writeln!(std::io::stderr(), "PORT_BUSY {e}");
        format!("port busy, address {addr}: {e}")
    })
}

pub(crate) fn start_server(
    gcx: Arc<GlobalContext>,
    ask_shutdown_receiver: std::sync::mpsc::Receiver<String>,
    foreground_workspace: bool,
) -> JoinHandle<Result<(), String>> {
    tokio::spawn(async move {
        use futures::FutureExt;
        let port = gcx.cmdline.http_port;
        let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
        let router = make_refact_http_server(app.clone());
        let (stop_listener, listener_stopped) = tokio::sync::oneshot::channel();
        let stop = async move {
            let _ = listener_stopped.await;
        };
        let server = if gcx.cmdline.daemon_endpoint.starts_with("https://") {
            let worker = https::worker::prepare(app, router, port).await?;
            worker.serve(stop).boxed()
        } else if !is_standalone(&gcx.cmdline) {
            let builder = bind_local(port)?;
            info!("Local HTTP server listening on {}", builder.local_addr());
            builder
                .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(stop)
                .map(|r| r.map_err(|e| format!("worker server: {e}")))
                .boxed()
        } else {
            let mut startup = StandaloneConfig::load(&gcx).await?;
            if let Some(host) = gcx.cmdline.http_host.as_deref() {
                startup.bind = Some(resolve_http_bind_addr(Some(host), false, port)?.ip());
            }
            let scope = standalone_scope(&gcx);
            let session_dir = if scope.starts_with("standalone-session-") {
                Some(
                    tempfile::Builder::new()
                        .prefix("network-")
                        .tempdir_in(&gcx.config_dir)
                        .map_err(|e| format!("create session directory: {e}"))?,
                )
            } else {
                None
            };
            let storage = session_dir
                .as_ref()
                .map_or(gcx.config_dir.as_path(), |dir| dir.path());
            let mut host = StandaloneHost {
                startup,
                path: storage.join(format!("network-{scope}.yaml")),
                port: gcx.cmdline.local_http_port(),
                app_id: gcx.app_searchable_id.lock().unwrap().clone(),
            };
            let mut settings = host.settings().await?;
            if port != 0 {
                settings.https.port = port;
            }
            let builder = if host.port != 0 && host.port == settings.https.port {
                None
            } else {
                let builder = bind_local(host.port)?;
                host.port = builder.local_addr().port();
                Some(builder)
            };
            let port = host.port;
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let live = https::NetworkServer::bind(
                host,
                settings,
                port,
                &gcx.config_dir,
                Some(app),
                &scope,
                router,
            )
            .await?;
            let active = live.network().settings();
            info!("Local HTTP server listening on {addr}");
            if active.https.enabled {
                info!("Browser: {}/", active.https.browser_origin(active.ip, port));
            }
            let context = gcx.clone();
            tokio::task::spawn_blocking(move || context.publish_local_http_port(port))
                .await
                .map_err(|e| format!("publish network control port task: {e}"))?
                .map_err(|e| format!("publish network control port: {e}"))?;
            if foreground_workspace {
                println!("Refact is running in the foreground. Press Ctrl-C to stop.");
                println!("Local UI: http://{addr}/");
                if active.https.enabled {
                    println!("UI: {}/", active.https.browser_origin(active.ip, port));
                    println!("Local CA: http://{addr}/refact-ca.crt");
                }
                std::io::stdout()
                    .flush()
                    .map_err(|e| format!("print UI address: {e}"))?;
            }
            async move {
                let _session_dir = session_dir;
                match builder {
                    Some(builder) => live.serve(builder, stop).await,
                    None => live.serve_listeners(stop).await,
                }
            }
            .boxed()
        };
        gcx.http_listening.send_replace(true);
        let gcx_for_shutdown = gcx.clone();
        let shutdown = tokio::spawn(async move {
            crate::global_context::block_until_signal(ask_shutdown_receiver, &gcx_for_shutdown)
                .await;
            gcx_for_shutdown.client_state.close();
            gcx_for_shutdown.event_bus.close();
            gcx_for_shutdown.http_listening.send_replace(false);
            gcx_for_shutdown.chat_sessions.1.activity.close();
            let _ = stop_listener.send(());
            let app = crate::app_state::AppState::from_gcx(gcx_for_shutdown).await;
            app.runtime
                .tool_jobs
                .scopes
                .begin_shutdown_requested("signal");
            crate::chat::close_all_chat_sessions(app.clone())
                .await
                .map_err(|error| {
                    format!("graceful shutdown could not confirm tool effects stopped: {error}")
                })?;
            crate::chat::trajectories::flush_all_trajectories(app)
                .await
                .map_err(|errors| {
                    format!(
                        "graceful shutdown trajectory flush failed: {}",
                        errors.join("; ")
                    )
                })
        });
        if let Err(e) = server.await {
            error!("server error: {e}");
            shutdown.abort();
            let _ = shutdown.await;
            return Err(e);
        }
        shutdown
            .await
            .map_err(|e| format!("shutdown worker failed: {e}"))?
    })
}
