//! Core's part of the engine's HTTP surface: the router assembly (`routers::make_refact_http_server`,
//! `routers::v1::make_v1_router`), the route modules other subsystems still keep in core, the GUI
//! and build-info handlers and the helpers they share. The engine's own handlers, the server start
//! and its mDNS advertisement live in refact-server, which registers its routes through
//! `crate::wiring::http` (`refact_server::install()`).

use std::net::{IpAddr, SocketAddr};

use axum::{
    http::{StatusCode, Uri},
    response::IntoResponse,
};
use tracing::info;

pub mod oauth_transport;
pub mod routers;
pub mod utils;

pub async fn handler_404(path: Uri) -> impl IntoResponse {
    info!("404 {}", path);
    (StatusCode::NOT_FOUND, format!("no handler for {}", path))
}

pub fn resolve_http_bind_addr(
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

#[derive(Clone, Debug, Default)]
pub struct GuiPublicOriginCandidates {
    pub origins: Vec<String>,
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
