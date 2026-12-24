//! JetBrains Air's extensions: `_meta.jetbrains.air`, and updates of its own. Only Air gets them.

mod children;
mod files;
mod index;
mod patch;
mod requests;
mod show;

use std::collections::BTreeSet;

use agent_client_protocol::v1::schema::Meta;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::features::Features;

pub(super) use children::{child_of, Children};
pub(super) use files::{report, wanted};
pub(super) use index::{archives_deleted, is_offered as has_index, refine, row, Subscriptions};
pub(super) use requests::fork_point;
pub(super) use show::*;

const VERSION: u64 = 1;

/// The extensions this agent has, whatever Air declares.
const CAPABILITIES: [&str; 7] = [
    "sessionFailure",
    "nativeSubagentSessions",
    "backgroundSubagents",
    "asyncTasks",
    "agentFileChangeReport",
    "recommendedValue",
    "diffPatch",
];

/// Air ends tasks and the sessions of child agents for good, at the latest with the connection, and
/// ignores what comes for them later. So whatever goes on gets another id: `<id>~<tag>`.
pub(super) fn new_tag() -> String {
    Uuid::new_v4().simple().to_string()[..8].to_owned()
}

/// Air's part of a `_meta`.
#[derive(Default)]
struct Record(Map<String, Value>);

impl Record {
    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.to_owned(), value.into());
    }

    /// `None` when there is nothing to say.
    fn meta(mut self) -> Option<Meta> {
        if self.0.is_empty() {
            return None;
        }
        self.set("version", VERSION);
        Some(Meta::from_iter([(
            "jetbrains".to_owned(),
            json!({"air": self.0}),
        )]))
    }
}

fn record(key: &str, value: impl Into<Value>) -> Option<Meta> {
    let mut record = Record::default();
    record.set(key, value);
    record.meta()
}

/// What Air declared in its `initialize`. `None` for every other client.
pub(super) fn declared(meta: Option<&Meta>) -> Option<BTreeSet<String>> {
    let air = meta?.get("jetbrains")?.get("air")?.as_object()?;
    let understood = air.get("version").and_then(Value::as_u64) >= Some(VERSION);
    let names = air.get("capabilities").filter(|_| understood);
    Some(
        names
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
    )
}

/// What the answer to Air's `initialize` adds.
pub(super) fn greeting(features: &Features) -> Option<Meta> {
    if !features.is_air() {
        return None;
    }
    let mut air = Record::default();
    let mut capabilities = CAPABILITIES.to_vec();
    if index::is_offered(features) {
        capabilities.extend(index::CAPABILITIES);
    }
    if index::has_text(features) {
        capabilities.push(index::TRANSCRIPT_TEXT);
    }
    air.set("capabilities", capabilities);
    air.set(
        "goal",
        json!({
            "version": 1,
            "controlMethod": requests::GOAL,
            "actions": ["set", "pause", "resume", "clear"],
        }),
    );
    let mut meta = air.meta()?;
    meta.insert("steering".into(), json!({"supported": true}));
    Some(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declares(air: Value) -> Option<BTreeSet<String>> {
        let meta = json!({"jetbrains": {"air": air}});
        declared(meta.as_object())
    }

    #[test]
    fn only_a_declaration_of_a_known_version_counts() {
        let names = |names: &[&str]| Some(names.iter().map(|&name| name.to_owned()).collect());
        let both = json!({"version": 1, "capabilities": ["diffPatch", "sessionFailure", 3]});
        assert_eq!(declares(both), names(&["diffPatch", "sessionFailure"]));
        // Still Air, but nothing is negotiated.
        assert_eq!(declares(json!({"capabilities": ["diffPatch"]})), names(&[]));
        assert_eq!(declares(json!({"version": 1})), names(&[]));
        assert_eq!(declares(json!("yes")), None);
        assert_eq!(declared(json!({"zed": {}}).as_object()), None);
        assert_eq!(declared(None), None);
    }
}
