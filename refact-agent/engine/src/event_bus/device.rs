//! The device topics (exec, voice, browser) share one scope rule and a registry of their tasks.
//! Browser keys are validated here; the exec and voice topics, device admission and start live in
//! refact-server, which validates its topics through `crate::wiring::server`, and the browser topics
//! in refact-integrations-rt (`crate::wiring::integrations`).

use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use tokio::task::JoinHandle;

static TASKS: parking_lot::Mutex<Vec<JoinHandle<()>>> = parking_lot::Mutex::new(Vec::new());

pub fn track(handle: JoinHandle<()>) {
    let mut tasks = TASKS.lock();
    tasks.retain(|task| !task.is_finished());
    tasks.push(handle);
}

pub fn scope_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn validate(key: &TopicKey) -> Option<Result<(), ErrorCode>> {
    match key.topic {
        Topic::ExecList | Topic::ExecProcess | Topic::VoiceStatus | Topic::VoiceTranscript => {
            Some(crate::wiring::server::validate_topic(key))
        }
        Topic::BrowserStatus | Topic::BrowserFrame | Topic::BrowserSelection => {
            Some(validate_browser(key))
        }
        _ => None,
    }
}

fn validate_browser(key: &TopicKey) -> Result<(), ErrorCode> {
    let Scope::Project {
        chat_id: None,
        resource_id,
        variant: None,
        ..
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    match key.topic {
        Topic::BrowserStatus if resource_id.is_none() => Ok(()),
        Topic::BrowserFrame | Topic::BrowserSelection
            if resource_id.as_deref().is_some_and(scope_id) =>
        {
            Ok(())
        }
        _ => Err(ErrorCode::InvalidScope),
    }
}
