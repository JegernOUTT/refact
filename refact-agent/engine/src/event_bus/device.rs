use std::collections::BTreeMap;

use refact_runtime_api::event_bus::{ControlRequest, ErrorCode, Scope, Topic, TopicKey};
use tokio::task::JoinHandle;

use crate::app_state::AppState;

static TASKS: parking_lot::Mutex<Vec<JoinHandle<()>>> = parking_lot::Mutex::new(Vec::new());

pub fn track(handle: JoinHandle<()>) {
    let mut tasks = TASKS.lock();
    tasks.retain(|task| !task.is_finished());
    tasks.push(handle);
}

pub(crate) fn scope_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn validate(key: &TopicKey) -> Option<Result<(), ErrorCode>> {
    match key.topic {
        Topic::ExecList | Topic::ExecProcess => Some(super::exec_topics::validate(key)),
        Topic::VoiceStatus | Topic::VoiceTranscript => Some(super::voice_topics::validate(key)),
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

pub(crate) async fn admission(
    app: &AppState,
    request: &ControlRequest,
    project: &str,
) -> BTreeMap<TopicKey, Result<(), ErrorCode>> {
    let keys = request
        .replace
        .iter()
        .flatten()
        .map(|interest| interest.key())
        .chain(request.reset.iter().flatten().cloned())
        .filter(|key| super::validate_project_key(key, project).is_ok())
        .collect::<std::collections::BTreeSet<_>>();
    let mut admitted = BTreeMap::new();
    for key in keys {
        let result = match key.topic {
            Topic::ExecList | Topic::ExecProcess => super::exec_topics::admit(app, &key).await,
            Topic::VoiceStatus | Topic::VoiceTranscript => {
                super::voice_topics::admit(app, &key).await
            }
            Topic::BrowserStatus | Topic::BrowserFrame | Topic::BrowserSelection => {
                crate::wiring::integrations::admit_browser_topic(app, &key).await
            }
            _ => continue,
        };
        admitted.insert(key, result);
    }
    admitted
}

pub(crate) async fn start(app: AppState) {
    super::exec_topics::start(&app).await;
    super::voice_topics::start(&app);
    crate::wiring::integrations::start_browser_topics(&app);
}
