//! The report of the files that a prompt changed, which Air asks for with the prompt.

use agent_client_protocol::v1::schema::{Meta, SessionUpdate};
use serde_json::{json, Value};

use super::show::alone;
use crate::features::Features;
use crate::update::{ChangedFiles, TurnEnd};

const MAX_PATHS: usize = 1024;
const MAX_PATH: usize = 4096;
/// Of the paths, as JSON. The whole report may have 256 KiB.
const MAX_BYTES: usize = 255 * 1024;
const UNCERTAINTY: &str = "Refact reports the changes that its editing tools confirmed. Shell \
    commands, generators and MCP tools can change files that it does not know of.";

/// The id of the report that Air wants. A request that breaks the contract is ignored.
pub(in crate::v1) fn wanted(meta: Option<&Meta>, features: &Features) -> Option<String> {
    let meta = meta.filter(|_| features.air_has("agentFileChangeReport"))?;
    let air = meta.get("jetbrains")?.get("air")?;
    let request = air.get("agentFileChangeReportRequest")?.as_object()?;
    let id = request.get("requestId")?.as_str()?;
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte);
    let valid = request.len() == 2
        && request.get("version") == Some(&json!(1))
        && (1..=128).contains(&id.len())
        && id.bytes().all(allowed);
    valid.then(|| id.to_owned())
}

pub(in crate::v1) fn report(request: &str, end: &TurnEnd, files: ChangedFiles) -> SessionUpdate {
    let unavailable = match end {
        TurnEnd::EndTurn | TurnEnd::MaxTokens | TurnEnd::Refusal => None,
        TurnEnd::Cancelled => Some("cancelled"),
        TurnEnd::Failed {
            code, ..
        } => match code.as_deref() {
            Some("no_model" | "not_sent" | "refused") => Some("notReported"),
            _ => Some("providerError"),
        },
    };
    let mut told = json!({"version": 1, "requestId": request});
    if let Some(reason) = unavailable {
        told["status"] = "unavailable".into();
        told["reason"] = reason.into();
    } else {
        let (paths, truncated) = fitting(files);
        told["status"] = "reported".into();
        told["paths"] = paths.into();
        told["declaredComplete"] = false.into();
        told["truncated"] = truncated.into();
        told["uncertainty"] = UNCERTAINTY.into();
    }
    alone("agentFileChangeReport", told)
}

/// The paths that Air accepts, and whether some are missing.
fn fitting(files: ChangedFiles) -> (Vec<Value>, bool) {
    let mut paths = Vec::new();
    let mut bytes = 0;
    let mut truncated = files.cut;
    for path in files.paths {
        let named = path
            .to_str()
            .filter(|path| path.chars().count() <= MAX_PATH && !path.chars().any(char::is_control));
        let Some(path) = named.map(Value::from) else {
            truncated = true;
            continue;
        };
        bytes += path.to_string().len() + 1;
        if paths.len() == MAX_PATHS || bytes > MAX_BYTES {
            return (paths, true);
        }
        paths.push(path);
    }
    (paths, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::Features;

    fn asked(request: Value) -> Option<String> {
        let features = Features {
            air: Some(["agentFileChangeReport".to_owned()].into()),
            ..Features::default()
        };
        let meta = json!({"jetbrains": {"air": {"agentFileChangeReportRequest": request}}});
        assert_eq!(wanted(meta.as_object(), &Features::default()), None);
        wanted(meta.as_object(), &features)
    }

    #[test]
    fn only_a_well_formed_request_is_answered() {
        let request = |id: &str| json!({"version": 1, "requestId": id});
        assert_eq!(asked(request("a.B_1:-")).as_deref(), Some("a.B_1:-"));
        let longest = "x".repeat(128);
        assert_eq!(asked(request(&longest)), Some(longest));
        for wrong in [
            request(""),
            request("a b"),
            request("ä"),
            request(&"x".repeat(129)),
            json!({"version": 2, "requestId": "a"}),
            json!({"requestId": "a"}),
            json!({"version": 1, "requestId": 5}),
            json!({"version": 1, "requestId": "a", "more": true}),
            json!("a"),
        ] {
            assert_eq!(asked(wrong.clone()), None, "{wrong}");
        }
    }

    #[test]
    fn a_report_keeps_to_its_bounds() {
        let files = |paths: Vec<String>| ChangedFiles {
            paths: paths.into_iter().map(Into::into).collect(),
            cut: false,
        };
        let many = |count| (0..count).map(|n| format!("/w/{n:05}")).collect();
        assert_eq!(fitting(files(many(MAX_PATHS))).1, false);
        let (paths, truncated) = fitting(files(many(MAX_PATHS + 1)));
        assert_eq!((paths.len(), truncated), (MAX_PATHS, true));

        let long = |n| format!("/w/{n:03}{}", "x".repeat(MAX_PATH - 6));
        let (paths, truncated) = fitting(files((0..100).map(long).collect()));
        assert!(truncated && !paths.is_empty());
        let report = json!(paths).to_string();
        assert!(report.len() <= MAX_BYTES + 2, "{}", report.len());

        let odd = vec!["/w/a".into(), "/w/b\nc".into(), long(0) + "x"];
        assert_eq!(fitting(files(odd)), (vec![json!("/w/a")], true));
    }
}
