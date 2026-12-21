use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use refact_server::http::https::{NetworkHost, NetworkSettings};
use super::{
    auth, config,
    mdns::MdnsAdvertisement,
    server,
    state::{self, DaemonState},
};

pub(super) struct Host {
    pub state: Arc<DaemonState>,
    pub local: SocketAddr,
    pub config_path: PathBuf,
    pub discovery: PathBuf,
    pub multi_user: bool,
}

impl NetworkHost for Host {
    type Advertisement = MdnsAdvertisement;

    fn validate(&self, next: NetworkSettings) -> Result<(), String> {
        next.https.validate_bind(next.ip)?;
        auth::validate_hooks_auth_policy(&self.state.config, next.ip)
    }

    fn advertise(&self, next: NetworkSettings) -> Option<MdnsAdvertisement> {
        let mut config = self.state.config.clone();
        config.https = next.https;
        config.mdns.enabled = Some(next.mdns);
        MdnsAdvertisement::start(&config, next.ip, self.local.port(), self.multi_user)
    }

    async fn save(&self, next: NetworkSettings) -> Result<(), String> {
        let update = self.state.update_state.lock().await;
        if self.state.is_shutting_down() || server::update_phase_active(&update.phase) {
            return Err("Daemon update or shutdown in progress".into());
        }
        let mut config = config::load_from_path(&self.config_path).await?;
        auth::validate_hooks_auth_policy(&config, next.ip)?;
        config.bind = next.ip.to_string();
        config.paired_lan = !next.ip.is_loopback();
        config.https = next.https;
        config.mdns.enabled = Some(next.mdns);
        config::save_to_path(&config, &self.config_path).await
    }

    async fn published(&self) -> Result<(), String> {
        let info = self
            .state
            .daemon_info(self.local.port(), self.local.ip().to_string());
        state::write_daemon_info_atomic(&self.discovery, &info).await?;
        self.state.event_bus.changed();
        Ok(())
    }
}
