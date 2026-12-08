use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::{
    Extension,
    http::{StatusCode, Uri},
    response::IntoResponse,
};
use hyper::Server;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use tokio::task::JoinHandle;
use tracing::{error, info};

use crate::global_context::GlobalContext;
use crate::http::routers::make_refact_http_server;

pub(crate) mod oauth_transport;
pub mod routers;
mod utils;

async fn handler_404(path: Uri) -> impl IntoResponse {
    info!("404 {}", path);
    (StatusCode::NOT_FOUND, format!("no handler for {}", path))
}

pub(crate) fn resolve_http_bind_addr(
    http_host: Option<&str>,
    inside_container: bool,
    port: u16,
) -> Result<SocketAddr, String> {
    let host = http_host
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .unwrap_or(if inside_container {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        });
    let ip = host
        .parse::<IpAddr>()
        .map_err(|error| format!("invalid --http-host '{host}': {error}"))?;
    Ok(SocketAddr::new(ip, port))
}

pub(crate) const MDNS_SERVICE_TYPE: &str = "_refact-lsp._tcp.local.";

#[derive(Clone, Debug, Default)]
pub struct GuiPublicOriginCandidates {
    pub origins: Vec<String>,
}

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

pub(crate) fn gui_public_origin_candidates(port: u16) -> GuiPublicOriginCandidates {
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

pub(crate) fn local_mdns_host_name() -> String {
    let hostname = hostname::get()
        .ok()
        .and_then(|value| value.into_string().ok())
        .map(|value| sanitize_mdns_label(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "refact".to_string());
    format!("{hostname}.local.")
}

pub(crate) fn local_mdns_browser_host() -> String {
    local_mdns_host_name().trim_end_matches('.').to_string()
}

fn sanitize_mdns_label(value: &str) -> String {
    value
        .chars()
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

impl MdnsRegistration {
    fn shutdown(self) {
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

pub(crate) fn should_advertise_mdns(cmdline: &crate::global_context::CommandLine) -> bool {
    cmdline.daemon_endpoint.is_empty()
}

fn start_mdns_advertisement(port: u16, app_searchable_id: String) -> Option<MdnsRegistration> {
    let daemon = match ServiceDaemon::new() {
        Ok(daemon) => daemon,
        Err(error) => {
            tracing::warn!("mDNS service daemon did not start: {}", error);
            return None;
        }
    };

    let host_name = local_mdns_host_name();
    let instance_name = format!(
        "Refact on {}",
        host_name.trim_end_matches(".local.").trim_end_matches('.')
    );
    let mut properties = HashMap::new();
    properties.insert("app".to_string(), "refact".to_string());
    properties.insert("path".to_string(), "/".to_string());
    properties.insert("id".to_string(), app_searchable_id);

    let service_info = match ServiceInfo::new(
        MDNS_SERVICE_TYPE,
        &instance_name,
        &host_name,
        "",
        port,
        Some(properties),
    ) {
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
        "mDNS advertising Refact GUI as http://{}:{}/ ({})",
        local_mdns_browser_host(),
        port,
        fullname
    );
    Some(MdnsRegistration {
        daemon,
        fullname,
    })
}

pub(crate) fn start_server(
    gcx: Arc<GlobalContext>,
    ask_shutdown_receiver: std::sync::mpsc::Receiver<String>,
    foreground_workspace: bool,
) -> JoinHandle<Result<(), String>> {
    let (port, is_inside_container, http_host) = {
        (
            gcx.cmdline.http_port,
            gcx.cmdline.inside_container,
            gcx.cmdline.http_host.clone(),
        )
    };
    let app_searchable_id = gcx.app_searchable_id.lock().unwrap().clone();
    tokio::spawn(async move {
        let addr = resolve_http_bind_addr(http_host.as_deref(), is_inside_container, port)?;
        if !addr.ip().is_loopback() {
            tracing::warn!(
                "HTTP server is listening on non-loopback address {}; local Refact APIs are reachable from the network if firewall rules allow it",
                addr
            );
        }
        let builder = Server::try_bind(&addr).map_err(|e| {
            let _ = write!(std::io::stderr(), "PORT_BUSY {}\n", e);
            format!("port busy, address {}: {}", addr, e)
        });
        match builder {
            Ok(builder) => {
                let addr = builder.local_addr();
                let port = addr.port();
                info!("HTTP server listening on {}", addr);
                let mdns = if should_advertise_mdns(&gcx.cmdline) {
                    start_mdns_advertisement(port, app_searchable_id.clone())
                } else {
                    None
                };
                let app_state = crate::app_state::AppState::from_gcx(gcx.clone()).await;
                let gui_origins = gui_public_origin_candidates(port);
                let router = make_refact_http_server(app_state).layer(Extension(gui_origins));
                if foreground_workspace {
                    println!("Refact is running in the foreground. Press Ctrl-C to stop.");
                    println!("UI: http://{addr}/");
                    std::io::stdout().flush().map_err(|error| format!("print UI address: {error}"))?;
                }
                gcx.http_listening.send_replace(true);
                let gcx_for_shutdown = gcx.clone();
                let (stop_listener, listener_stopped) = tokio::sync::oneshot::channel();
                let (drained, drain_completed) = tokio::sync::oneshot::channel();
                let shutdown = tokio::spawn(async move {
                    crate::global_context::block_until_signal(ask_shutdown_receiver, &gcx_for_shutdown)
                        .await;
                    gcx_for_shutdown.client_state.close();
                    gcx_for_shutdown.event_bus.close();
                    gcx_for_shutdown.http_listening.send_replace(false);
                    gcx_for_shutdown.chat_sessions.1.activity.close();
                    let _ = stop_listener.send(());
                    if let Some(mdns) = mdns {
                        mdns.shutdown();
                    }
                    let app = crate::app_state::AppState::from_gcx(gcx_for_shutdown).await;
                    app.runtime
                        .tool_jobs
                        .scopes
                        .begin_shutdown_requested("signal");
                    if let Err(error) = crate::chat::close_all_chat_sessions(app.clone()).await {
                        error!(
                            ?error,
                            "graceful shutdown blocked: job effects remain unresolved; tool admission is closed, restart the engine"
                        );
                        // The graceful-shutdown future must not resolve as if all
                        // effects had stopped. The process can still be forced to
                        // exit externally, but that is not a successful drain.
                        std::future::pending::<()>().await;
                    }
                    let saved = match crate::chat::trajectories::flush_all_trajectories(app).await {
                        Ok(()) => true,
                        Err(errors) => {
                            for error in errors {
                                error!("graceful shutdown trajectory flush failed: {}", error);
                            }
                            false
                        }
                    };
                    let _ = drained.send(saved);
                });
                let server = builder
                    .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                    .with_graceful_shutdown(async move {
                        let _ = listener_stopped.await;
                    });
                let resp = server
                    .await
                    .map_err(|e| format!("HTTP server error: {}", e));
                if let Err(e) = resp {
                    error!("server error: {}", e);
                    shutdown.abort();
                    let _ = shutdown.await;
                    return Err(e);
                } else {
                    let confirmed = drain_completed.await;
                    match (shutdown.await, confirmed) {
                        (Ok(()), Ok(true)) => info!("clean shutdown"),
                        (Ok(()), Ok(false)) => tracing::warn!("shutdown completed with unsaved chats"),
                        (Ok(()), Err(_)) => error!("shutdown worker exited without confirming its drain"),
                        (Err(error), _) => {
                            error!(%error, "shutdown worker failed before drain completed")
                        }
                    }
                }
            }
            Err(e) => return Err(e),
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_bind_defaults_to_loopback() {
        let addr = resolve_http_bind_addr(None, false, 8001).unwrap();
        assert_eq!(addr.to_string(), "127.0.0.1:8001");
    }
}
