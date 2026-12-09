//! Admission and start of the device topics. Core keeps their scope rule, task registry and key
//! validation (`refact_lsp::event_bus::device`); the browser topics are reached through
//! `refact_lsp::wiring::integrations`.

use std::collections::BTreeMap;

use refact_runtime_api::event_bus::{ControlRequest, ErrorCode, Topic, TopicKey};

use crate::app_state::AppState;

pub(crate) use refact_lsp::event_bus::device::{scope_id, track};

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
