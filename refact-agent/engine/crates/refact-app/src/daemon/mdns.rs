use std::collections::HashMap;
use std::net::IpAddr;

use mdns_sd::{ServiceDaemon, ServiceInfo};

use crate::daemon::config::DaemonConfig;

pub(crate) struct MdnsAdvertisement {
    daemon: ServiceDaemon,
    fullname: String,
}

impl MdnsAdvertisement {
    pub(crate) fn start(
        config: &DaemonConfig,
        bind_ip: IpAddr,
        port: u16,
        multi_user: bool,
    ) -> Option<Self> {
        if !should_advertise(config, bind_ip) {
            tracing::debug!("daemon mDNS advertisement disabled for bind {bind_ip}");
            return None;
        }
        let daemon = match ServiceDaemon::new() {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("daemon mDNS service did not start: {e}");
                return None;
            }
        };
        let service_info = match service_info(config, port, multi_user) {
            Ok(info) => info.enable_addr_auto(),
            Err(e) => {
                tracing::warn!("daemon mDNS service info invalid: {e}");
                let _ = daemon.shutdown();
                return None;
            }
        };
        let fullname = service_info.get_fullname().to_string();
        if let Err(e) = daemon.register(service_info) {
            tracing::warn!("daemon mDNS register failed {fullname}: {e}");
            let _ = daemon.shutdown();
            return None;
        }
        tracing::info!(
            "daemon mDNS advertising as {}/ ({fullname})",
            config.https.mdns_origin(port),
        );
        Some(MdnsAdvertisement {
            daemon,
            fullname,
        })
    }
}

impl Drop for MdnsAdvertisement {
    fn drop(&mut self) {
        if let Err(e) = self.daemon.unregister(&self.fullname) {
            tracing::warn!("failed to unregister daemon mDNS {}: {e}", self.fullname);
        }
        if let Err(e) = self.daemon.shutdown() {
            tracing::warn!("failed to stop daemon mDNS: {e}");
        }
    }
}

pub(crate) fn should_advertise(config: &DaemonConfig, bind_ip: IpAddr) -> bool {
    if !config.https.enabled || bind_ip.is_loopback() {
        return false;
    }
    config
        .mdns
        .enabled
        .unwrap_or_else(|| !bind_ip.is_loopback())
}

pub(crate) fn service_properties(auth_enabled: bool) -> HashMap<String, String> {
    let mut properties = HashMap::new();
    properties.insert("app".to_string(), "refact".to_string());
    properties.insert("path".to_string(), "/".to_string());
    properties.insert(
        "auth".to_string(),
        if auth_enabled { "required" } else { "none" }.to_string(),
    );
    properties
}

fn service_info(
    config: &DaemonConfig,
    port: u16,
    multi_user: bool,
) -> mdns_sd::Result<ServiceInfo> {
    let host_name = refact_server::http::local_mdns_host_name();
    let mut properties =
        service_properties(config.https.enabled || config.auth.enabled || multi_user);
    properties.insert("scheme".into(), config.https.transport().scheme().into());
    ServiceInfo::new(
        refact_server::http::MDNS_SERVICE_TYPE,
        instance_name(),
        &host_name,
        "",
        config.https.public_port(port),
        Some(properties),
    )
}

fn instance_name() -> &'static str {
    "Refact Daemon"
}

#[cfg(test)]
mod tests {
    use crate::daemon::config::{AuthConfig, DaemonConfig, MdnsConfig};

    use super::*;

    #[test]
    fn mdns_default_advertises_only_non_loopback_binds() {
        let config = DaemonConfig::default();

        assert!(!should_advertise(&config, "127.0.0.1".parse().unwrap()));
        assert!(!should_advertise(&config, "::1".parse().unwrap()));
        assert!(should_advertise(&config, "0.0.0.0".parse().unwrap()));
        assert!(should_advertise(&config, "192.168.1.10".parse().unwrap()));
    }

    #[test]
    fn mdns_explicit_enable_and_disable_are_honored() {
        let enabled = DaemonConfig {
            mdns: MdnsConfig {
                enabled: Some(true),
            },
            ..DaemonConfig::default()
        };
        let disabled = DaemonConfig {
            mdns: MdnsConfig {
                enabled: Some(false),
            },
            ..DaemonConfig::default()
        };

        assert!(!should_advertise(&enabled, "127.0.0.1".parse().unwrap()));
        assert!(should_advertise(&enabled, "0.0.0.0".parse().unwrap()));
        assert!(!should_advertise(&disabled, "0.0.0.0".parse().unwrap()));
    }

    #[test]
    fn mdns_txt_auth_flag_reflects_auth_config() {
        assert_eq!(service_properties(false).get("auth").unwrap(), "none");
        assert_eq!(service_properties(true).get("auth").unwrap(), "required");

        let required = DaemonConfig {
            auth: AuthConfig {
                enabled: true,
                token: Some("secret".to_string()),
                ..Default::default()
            },
            ..DaemonConfig::default()
        };
        assert_eq!(
            service_properties(required.auth.enabled)
                .get("auth")
                .unwrap(),
            "required"
        );
    }

    #[test]
    fn https_advertises_browser_port_without_changing_control_or_disclosing_auth() {
        let config: DaemonConfig = serde_yaml::from_str("bind: 0.0.0.0\nport: 0\nmdns: {enabled: true}\nhttps: {enabled: true, port: 8444, certificate: auto}\nauth: {enabled: true, token: fixture}\n").unwrap();
        let (listener, ip) = crate::daemon::server::bind_listener_for_mode(&config, false).unwrap();
        let local = listener.local_addr().unwrap();
        assert!(local.ip().is_loopback() && ip.is_unspecified());
        assert!(should_advertise(&config, ip));
        let record = service_info(&config, local.port(), false).unwrap();
        assert_eq!(record.get_port(), 8444);
        assert_eq!(record.get_property_val_str("scheme"), Some("https"));
        assert_eq!(record.get_property_val_str("auth"), Some("required"));
        assert_eq!(
            record.get_hostname(),
            refact_server::http::local_mdns_host_name()
        );
        let mut no_auth = config;
        no_auth.auth.enabled = false;
        let (_, ip) = crate::daemon::server::bind_listener_for_mode(&no_auth, false).unwrap();
        assert!(ip.is_loopback() && !should_advertise(&no_auth, ip));
    }

    #[test]
    fn mdns_instance_name_is_generic() {
        assert_eq!(instance_name(), "Refact Daemon");
    }
}
