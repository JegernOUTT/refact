use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use headless_chrome::Tab;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::oneshot;

use super::page_scripts::{next_id, page_frames, parse_report, PageScript};
use super::TabInstall;
use crate::{BindingCall, RuntimeOwnership, WorldManager};

const BINDING: &str = "shell-key-prevented";
const SCRIPT: PageScript = PageScript::new(include_str!("scripts/key_prevented.js"));
pub const REPORT_TIMEOUT: Duration = Duration::from_millis(150);

struct Request {
    owner: Weak<RuntimeOwnership>,
    epoch: u64,
    tab_id: String,
    sender: oneshot::Sender<bool>,
}

static PENDING: Mutex<Option<HashMap<String, Request>>> = Mutex::new(None);

#[derive(Deserialize)]
struct Report {
    id: String,
    prevented: bool,
}

fn on_report(call: BindingCall) {
    let Some(report) = parse_report::<Report>(&call) else {
        return;
    };
    let mut guard = PENDING.lock().unwrap_or_else(|error| error.into_inner());
    let Some(pending) = guard.as_mut() else {
        return;
    };
    let Some(request) = pending.get(&report.id) else {
        return;
    };
    if request.tab_id != call.tab_target_id
        || !request
            .owner
            .upgrade()
            .is_some_and(|owner| owner.is_connection_epoch(request.epoch))
    {
        return;
    }
    if let Some(request) = pending.remove(&report.id) {
        let _ = request.sender.send(report.prevented);
    }
}

pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    context
        .world
        .register_binding_callback(BINDING, Arc::new(on_report));
    context
        .tab
        .call_method(
            headless_chrome::protocol::cdp::Page::AddScriptToEvaluateOnNewDocument {
                source: include_str!("scripts/pointer_release.js").into(),
                world_name: Some(crate::UTILITY_WORLD_NAME.into()),
                include_command_line_api: None,
                run_immediately: Some(true),
            },
        )
        .map_err(|error| format!("Could not install pointer-release guard: {error}"))?;
    Ok(())
}

pub struct Probe {
    id: String,
    receiver: oneshot::Receiver<bool>,
}

impl Probe {
    pub fn arm(
        owner: &Arc<RuntimeOwnership>,
        epoch: u64,
        world: &WorldManager,
        tab: &Tab,
        code: &str,
    ) -> Option<Self> {
        let (sender, receiver) = oneshot::channel();
        let id = next_id("key-");
        PENDING
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(
                id.clone(),
                Request {
                    owner: Arc::downgrade(owner),
                    epoch,
                    tab_id: tab.get_target_id().clone(),
                    sender,
                },
            );
        let probe = Self {
            id,
            receiver,
        };
        let args = [json!(&probe.id), json!(code)];
        let mut installed = false;
        for frame in page_frames(tab).ok()? {
            installed |= SCRIPT.call(world, tab, &frame, "arm", &args).is_ok();
        }
        installed.then_some(probe)
    }

    pub async fn report(&mut self) -> Option<bool> {
        tokio::time::timeout(REPORT_TIMEOUT, &mut self.receiver)
            .await
            .ok()?
            .ok()
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if let Some(pending) = PENDING
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
        {
            pending.remove(&self.id);
        }
    }
}
