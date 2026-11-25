pub mod activity;
pub mod auth;
pub mod chooser;
pub mod clipboard;
pub mod context_menu;
pub mod copy_image;
pub mod dialogs;
pub mod downloads;
pub mod events;
pub mod favicon;
pub mod find;
#[cfg(test)]
mod find_parity_tests;
pub mod journal;
pub mod keys;
pub mod oopif;
mod page_scripts;
pub mod tab_state;
pub mod uploads;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use headless_chrome::protocol::cdp::types::Event;
use headless_chrome::Tab;
use tokio::sync::Notify;

use crate::{tab_gate::TabGate, BrowserRuntime, DownloadMonitor, RuntimeOwnership, WorldManager};

pub struct TabInstall<'a> {
    pub ownership: &'a Arc<RuntimeOwnership>,
    pub tab: &'a Arc<Tab>,
    pub world: &'a WorldManager,
    pub gate: &'a Arc<TabGate>,
    pub epoch: u64,
}

#[derive(Debug)]
pub enum PromptError {
    Stale,
    Failed(String),
}

pub fn install_tab(runtime: &mut BrowserRuntime, tab: &Arc<Tab>) -> Result<(), String> {
    if runtime.ownership.shell_events().is_none() {
        return Ok(());
    }
    let gate = runtime.tab_gate(tab.get_target_id());
    let context = TabInstall {
        ownership: &runtime.ownership,
        tab,
        world: &runtime.world_manager,
        gate: &gate,
        epoch: runtime.ownership.connection_epoch(),
    };
    type Hook = fn(&TabInstall<'_>) -> Result<(), String>;
    let hooks: [(&str, Hook); 9] = [
        ("tab_state", tab_state::install),
        ("favicon", favicon::install),
        ("dialogs", dialogs::install),
        ("auth", auth::install),
        ("chooser", chooser::install),
        ("find", find::install),
        ("context_menu", context_menu::install),
        ("clipboard", clipboard::install),
        ("keys", keys::install),
    ];
    install_hooks(
        hooks,
        |(_, hook)| hook(&context),
        |(name, _), error| {
            tracing::warn!(hook = name, tab_id = tab.get_target_id(), %error, "Browser shell hook installation failed");
        },
    );
    if let Some(meta) = runtime.tab_meta.get(tab.get_target_id()) {
        tab_state::sync_meta(&runtime.ownership, tab.get_target_id(), meta);
    }
    Ok(())
}

fn install_hooks<T>(
    hooks: impl IntoIterator<Item = T>,
    mut install: impl FnMut(&T) -> Result<(), String>,
    mut failed: impl FnMut(&T, String),
) {
    for hook in hooks {
        if let Err(error) = install(&hook) {
            failed(&hook, error);
        }
    }
}

pub(crate) struct Services {
    stopping: Arc<AtomicBool>,
    pump: JoinHandle<()>,
}

impl Services {
    pub(crate) fn start(
        ownership: &Arc<RuntimeOwnership>,
        monitor: Arc<DownloadMonitor>,
        shutdown: Arc<AtomicBool>,
        adoption: Arc<Notify>,
    ) -> Result<Self, String> {
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let weak = Arc::downgrade(ownership);
        downloads::use_incoming(ownership, &monitor);
        let pump = std::thread::Builder::new()
            .name("browser-shell-pump".into())
            .spawn(move || {
                run_pump(weak, monitor, shutdown, stop, adoption);
            })
            .map_err(|error| format!("Could not start browser shell pump: {error}"))?;
        Ok(Self {
            stopping,
            pump,
        })
    }

    pub(crate) fn stop(self) {
        self.stopping.store(true, Ordering::Release);
        self.pump.thread().unpark();
        let _ = self.pump.join();
    }
}

fn pump_interval(interactive: bool) -> Duration {
    Duration::from_millis(if interactive { 50 } else { 200 })
}

fn run_pump(
    ownership: Weak<RuntimeOwnership>,
    monitor: Arc<DownloadMonitor>,
    shutdown: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    adoption: Arc<Notify>,
) {
    let discovered_epoch = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let observed_epoch = discovered_epoch.clone();
    let observed_owner = ownership.clone();
    let observed_monitor = Arc::downgrade(&monitor);
    monitor.install_shell_observer(Arc::new(move |event| {
        let epoch = observed_epoch.load(Ordering::Acquire);
        if let (Some(ownership), Some(monitor)) =
            (observed_owner.upgrade(), observed_monitor.upgrade())
        {
            if ownership.is_connection_epoch(epoch) {
                dispatch(&ownership, epoch, &monitor, &adoption, event);
            }
        }
    }));
    let mut retry_at = None;
    while !shutdown.load(Ordering::Acquire) && !stopping.load(Ordering::Acquire) {
        let Some(ownership) = ownership.upgrade().filter(|o| o.is_current_generation()) else {
            break;
        };
        let epoch = ownership.connection_epoch();
        if discovered_epoch.load(Ordering::Acquire) != epoch
            && retry_at.is_none_or(|at| std::time::Instant::now() >= at)
        {
            // Drain callbacks from the retired epoch before replaying discovery.
            monitor.drain_shell_events();
            discovered_epoch.store(epoch, Ordering::Release);
            match monitor.refresh_shell_discovery() {
                Ok(()) => retry_at = None,
                Err(error) => {
                    discovered_epoch.store(u64::MAX, Ordering::Release);
                    retry_at = Some(std::time::Instant::now() + Duration::from_secs(1));
                    tracing::warn!("Browser shell discovery failed: {error}");
                }
            }
        }
        monitor.drain_shell_events();
        let mut interactive = false;
        if let Some(hub) = ownership.shell_events() {
            hub.flush_due();
            tab_state::tick(&ownership, epoch);
            interactive = hub.subscriber_count() != 0 || hub.has_pending_patches();
        }
        drop(ownership);
        std::thread::park_timeout(pump_interval(interactive));
    }
}

fn dispatch(
    ownership: &RuntimeOwnership,
    epoch: u64,
    monitor: &DownloadMonitor,
    adoption: &Notify,
    event: &Event,
) {
    match event {
        Event::TargetCreated(event) => {
            let info = &event.params.target_info;
            tab_state::target_created(ownership, epoch, info);
            if info.Type == "page"
                && ownership
                    .shell_events()
                    .is_some_and(|e| e.needs_adoption(&info.target_id))
            {
                adoption.notify_one();
            }
        }
        Event::TargetInfoChanged(event) => {
            let info = &event.params.target_info;
            tab_state::target_changed(ownership, epoch, info);
            if info.Type == "page"
                && ownership
                    .shell_events()
                    .is_some_and(|e| e.needs_adoption(&info.target_id))
            {
                adoption.notify_one();
            }
        }
        Event::TargetDestroyed(event) => {
            let id = &event.params.target_id;
            tab_state::target_destroyed(ownership, epoch, id);
            if let Some(hub) = ownership.shell_events() {
                hub.target_gone(id);
            }
            ownership.shell_journal().forget_tab(id);
        }
        Event::TargetCrashed(event) => {
            tab_state::target_crashed(ownership, epoch, &event.params.target_id)
        }
        Event::BrowserDownloadWillBegin(_) | Event::BrowserDownloadProgress(_) => {
            downloads::browser_event(ownership, epoch, monitor, event)
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_feature_hook_is_reported_and_does_not_skip_later_hooks() {
        let mut attempted = Vec::new();
        let mut failed = Vec::new();
        install_hooks(
            ["first", "broken", "last"],
            |name| {
                attempted.push(*name);
                if *name == "broken" {
                    Err("CDP refused".to_owned())
                } else {
                    Ok(())
                }
            },
            |name, error| failed.push((*name, error)),
        );
        assert_eq!(attempted, ["first", "broken", "last"]);
        assert_eq!(failed, [("broken", "CDP refused".to_owned())]);
    }
}
