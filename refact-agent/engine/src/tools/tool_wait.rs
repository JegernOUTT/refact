use std::collections::HashMap;
use std::sync::Arc;
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ContextEnum;
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct WaitOutput {
    pub kind: String,
    pub outcome: String,
    pub detail: Value,
}

pub fn attach_wait_output(kind: &str, messages: &mut [ContextEnum]) {
    for context in messages {
        let ContextEnum::ChatMessage(message) = context else {
            continue;
        };
        if message.role != "tool" {
            continue;
        }
        let text = message.content.content_text_only();
        let detail = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
            message
                .extra
                .get("exec")
                .cloned()
                .unwrap_or_else(|| json!({"evidence":text}))
        });
        let outcome = detail
            .get("outcome")
            .and_then(Value::as_str)
            .or_else(|| text.lines().find_map(|line| line.strip_prefix("outcome: ")))
            .unwrap_or("unknown")
            .to_string();
        let output = WaitOutput {
            kind: kind.into(),
            outcome,
            detail,
        };
        message.extra.insert(
            refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
            serde_json::to_value(output).expect("wait output is serializable"),
        );
    }
}

pub struct ToolWait {
    pub config_path: String,
}

#[async_trait]
impl Tool for ToolWait {
    fn tool_description(&self) -> ToolDesc {
        let task_schema = super::tool_task_check_agents::agent_status_input_schema();
        let mut task_properties = task_schema["properties"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        task_properties.insert("kind".into(), json!({"const":"task_agents"}));
        let quiet = json!({"type":"boolean", "default":false});
        let mut push_schema = refact_core::chat_types::PushMode::schema();
        push_schema["description"] = json!("Duration ticks only: preempt now, append at next boundary (default), when_idle after turn.");
        ToolDesc {
            name:"wait".into(), display_name:"Wait".into(),
            source:ToolSource {source_type:ToolSourceType::Builtin,config_path:self.config_path.clone()},
            experimental:false, allow_parallel:true,
            description:"Interruption never cancels the target. Use task_agents with card_ids for board cards, agents with exact agent_ids for children (not chat IDs). For agents/process, target.quiet=true defers only routine progress when all waits opt in. Duration alone uses target.description and top-level push; ticks follow the wait result.".into(),
            input_schema:json!({"type":"object","additionalProperties":false,"properties":{
                "target":{"oneOf":[
                    {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"duration"},"duration_ms":{"type":"integer","minimum":100},"tick_interval_ms":{"type":"integer","minimum":5000},"description":{"type":"string","minLength":1,"maxLength":80,"pattern":"\\S","description":"Required nonblank reason for this duration wait, at most 80 trimmed characters."}},"required":["kind","duration_ms","description"]},
                    {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"process"},"process_id":{"type":"string","minLength":1},"quiet":quiet},"required":["kind","process_id"]},
                    {"type":"object","additionalProperties":false,"properties":{"kind":{"const":"agents"},"agent_ids":{"type":"array","minItems":1,"items":{"type":"string","minLength":1}},"quiet":quiet},"required":["kind","agent_ids"]},
                    {"type":"object","additionalProperties":false,"properties":task_properties,"required":["kind"]}
                ]},
                "timeout_ms":{"type":"integer","minimum":0,"description":"Optional timeout for non-duration targets only. Task agents require at least 30000 ms in whole seconds."},
                "push":push_schema
            },"required":["target"]}), output_schema:Some(refact_tool_api::tool_output::output_schema_for::<WaitOutput>()),annotations:None,
        }
    }
    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (kind, mut operation) = parse_wait_request(args)?;
        let (changed, mut messages) = match kind {
            "duration" => {
                super::tool_sleep::execute_duration_wait(ccx, tool_call_id, &operation).await
            }
            "process" => {
                super::tool_process::execute_process_wait(ccx, tool_call_id, &operation).await
            }
            "agents" => {
                crate::wiring::agents::execute_agents_wait(ccx, tool_call_id, &operation).await
            }
            "task_agents" => {
                if let Some(value) = operation.remove("timeout_ms") {
                    let ms = value.as_u64().ok_or("timeout_ms must be an integer")?;
                    if ms < 30_000 {
                        return Err("task_agents timeout_ms must be at least 30000".into());
                    }
                    if ms % 1000 != 0 {
                        return Err("task_agents timeout_ms must use whole seconds".into());
                    }
                    operation.insert("wake_up_after_secs".into(), json!(ms / 1000));
                }
                crate::wiring::agents::execute_task_agents_wait(ccx, tool_call_id, &operation)
                    .await
            }
            _ => unreachable!(),
        }?;
        attach_wait_output(kind, &mut messages);
        Ok((changed, messages))
    }
    fn has_config_path(&self) -> Option<String> {
        Some(self.config_path.clone())
    }
}

/// Registration precedes tool dispatch. Invalid requests must not opt other
/// concurrent waits into suppressing interrupts; dispatch reports the error.
pub(crate) fn quiet_wait_requested(args: &HashMap<String, Value>) -> bool {
    args.get("target").and_then(|target| target.get("quiet")) == Some(&Value::Bool(true))
        && parse_wait_request(args).is_ok()
}

fn parse_wait_request(
    args: &HashMap<String, Value>,
) -> Result<(&str, HashMap<String, Value>), String> {
    for key in args.keys() {
        if !matches!(
            key.as_str(),
            "target" | "description" | "timeout_ms" | "push"
        ) {
            return Err(format!("Unknown argument '{key}'"));
        }
    }
    let target = args
        .get("target")
        .and_then(Value::as_object)
        .ok_or("target must be an object")?;
    let kind = target
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("target.kind is required")?;
    let fields: &[&str] = match kind {
        "duration" => &["kind", "duration_ms", "tick_interval_ms", "description"],
        "process" => &["kind", "process_id", "quiet"],
        "agents" => &["kind", "agent_ids", "quiet"],
        "task_agents" => &[
            "kind",
            "task_id",
            "card_ids",
            "status_filter",
            "format",
            "priority_filter",
            "min_age_minutes",
            "sort",
            "limit",
            "offset",
            "since_seq",
            "group_by",
        ],
        _ => return Err("target.kind must be duration, process, agents, or task_agents".into()),
    };
    for key in target.keys() {
        if !fields.contains(&key.as_str()) {
            if key == "push" && kind == "duration" {
                return Err(format!(
                    "target.push is not supported; place push at the top level for duration only. Example: {}",
                    json!({"target":{"kind":"duration","duration_ms":100,"description":"Wait briefly"},"push":"append"})
                ));
            }
            if key == "push" || key == "description" {
                return Err(format!(
                    "target.{key} is not applicable to {kind}; description and push apply only to duration (push at the top level). Example: {}",
                    minimal_wait_example(kind)
                ));
            }
            if matches!(
                (kind, key.as_str()),
                ("agents", "card_ids") | ("task_agents", "agent_ids")
            ) {
                return Err("Use target.kind=task_agents with card_ids for board cards, or target.kind=agents with agent_ids for ordinary background subagents".into());
            }
            return Err(format!("'{key}' is not applicable to {kind}"));
        }
    }
    if target.get("quiet").is_some_and(|value| !value.is_boolean()) {
        return Err("target.quiet must be a boolean".into());
    }
    if kind == "duration" && args.contains_key("timeout_ms") {
        return Err("timeout_ms is not applicable to duration".into());
    }
    if kind != "duration" && (args.contains_key("description") || args.contains_key("push")) {
        return Err(format!(
            "description and push apply only to duration; omit both for {kind}. Example: {}",
            minimal_wait_example(kind)
        ));
    }
    let mut operation: HashMap<String, Value> = target
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "kind" | "quiet"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if kind == "duration" {
        let nested = target.get("description");
        let legacy = args.get("description");
        for value in [nested, legacy].into_iter().flatten() {
            if !value.is_string() {
                return Err("description must be a string".into());
            }
        }
        if let (Some(nested), Some(legacy)) = (nested, legacy) {
            if nested.as_str().map(str::trim) != legacy.as_str().map(str::trim) {
                return Err("Conflicting target.description and top-level description".into());
            }
        }
        let description = nested
            .or(legacy)
            .and_then(Value::as_str)
            .ok_or("Missing required argument 'description'")?
            .trim();
        if description.is_empty() {
            return Err("description must be a non-empty string".into());
        }
        if description.chars().count() > 80 {
            return Err(format!(
                "target.description must be at most 80 trimmed characters; shorten the reason. Example: {}",
                minimal_wait_example("duration")
            ));
        }
        operation.insert("description".into(), json!(description));
    }
    for key in ["push", "timeout_ms"] {
        if let Some(value) = args.get(key) {
            operation.insert(key.into(), value.clone());
        }
    }
    Ok((kind, operation))
}

fn minimal_wait_example(kind: &str) -> Value {
    let target = match kind {
        "duration" => json!({"kind":"duration","duration_ms":100,"description":"Wait briefly"}),
        "process" => json!({"kind":"process","process_id":"exec_..."}),
        "agents" => json!({"kind":"agents","agent_ids":["bgagent-..."]}),
        "task_agents" => json!({"kind":"task_agents"}),
        _ => unreachable!(),
    };
    json!({"target": target})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_example_parses(error: &str) {
        let example = error
            .split("Example: ")
            .nth(1)
            .expect("actionable JSON example");
        let args: HashMap<String, Value> = serde_json::from_str(example).unwrap();
        parse_wait_request(&args).unwrap();
    }

    #[test]
    fn quiet_wait_is_an_opt_in_for_process_and_agents_only() {
        let schema = ToolWait {
            config_path: String::new(),
        }
        .tool_description()
        .input_schema;
        for variant in schema["properties"]["target"]["oneOf"].as_array().unwrap() {
            let properties = &variant["properties"];
            let kind = properties["kind"]["const"].as_str().unwrap();
            let supported = matches!(kind, "process" | "agents");
            assert_eq!(properties.get("quiet").is_some(), supported);
            if supported {
                assert_eq!(properties["quiet"]["type"], "boolean");
                assert_eq!(properties["quiet"]["default"], false);
            }
            let mut args: HashMap<String, Value> =
                serde_json::from_value(minimal_wait_example(kind)).unwrap();
            assert!(!quiet_wait_requested(&args));
            args.insert("quiet".into(), json!(true));
            assert!(parse_wait_request(&args).is_err());
            args.remove("quiet");
            if supported {
                args.insert("timeout_ms".into(), json!(1234));
            }
            for value in [
                json!(true),
                json!(false),
                json!("true"),
                json!(1),
                Value::Null,
            ] {
                args.get_mut("target").unwrap()["quiet"] = value.clone();
                assert_eq!(quiet_wait_requested(&args), supported && value == true);
                let result = parse_wait_request(&args);
                if supported && value.is_boolean() {
                    let (_, operation) = result.unwrap();
                    assert!(!operation.contains_key("quiet"));
                    assert_eq!(operation["timeout_ms"], 1234);
                } else {
                    assert!(result.unwrap_err().contains("quiet"));
                }
            }
        }
    }

    #[test]
    fn wait_rejects_misplaced_fields_with_valid_examples() {
        for kind in ["process", "agents", "task_agents"] {
            for field in ["description", "push"] {
                for nested in [false, true] {
                    let mut request = minimal_wait_example(kind);
                    let value = if field == "push" {
                        json!("append")
                    } else {
                        json!("Wait briefly")
                    };
                    if nested {
                        request["target"][field] = value;
                    } else {
                        request[field] = value;
                    }
                    let args = serde_json::from_value(request).unwrap();
                    let error = parse_wait_request(&args).unwrap_err();
                    assert!(error.contains("only to duration"));
                    assert_example_parses(&error);
                }
            }
        }
        let mut request = minimal_wait_example("duration");
        request["target"]["push"] = json!("append");
        let error = parse_wait_request(&serde_json::from_value(request).unwrap()).unwrap_err();
        assert!(error.contains("place push at the top level"));
        assert_example_parses(&error);
    }

    #[test]
    fn wait_duration_description_limit_counts_trimmed_characters() {
        for legacy in [false, true] {
            for (length, valid) in [(80, true), (81, false)] {
                let mut request = minimal_wait_example("duration");
                let value = json!(format!(" {} ", "é".repeat(length)));
                if legacy {
                    request["target"]
                        .as_object_mut()
                        .unwrap()
                        .remove("description");
                    request["description"] = value;
                } else {
                    request["target"]["description"] = value;
                }
                let args = serde_json::from_value(request).unwrap();
                let result = parse_wait_request(&args);
                if valid {
                    assert_eq!(result.unwrap().1["description"], "é".repeat(length));
                } else {
                    let error = result.unwrap_err();
                    assert!(error.contains("at most 80 trimmed characters"));
                    assert_example_parses(&error);
                }
            }
        }
    }

    #[test]
    fn agent_wait_targets_keep_card_and_child_identifiers_separate() {
        for (kind, supported, wrong, id) in [
            ("agents", "agent_ids", "card_ids", "bgagent-1"),
            ("task_agents", "card_ids", "agent_ids", "T-1"),
        ] {
            let args = HashMap::from([("target".into(), json!({"kind":kind, (supported):[id]}))]);
            let (parsed, operation) = parse_wait_request(&args).unwrap();
            assert_eq!(parsed, kind);
            assert_eq!(operation[supported], json!([id]));
            let args = HashMap::from([("target".into(), json!({"kind":kind, (wrong):[id]}))]);
            let error = parse_wait_request(&args).unwrap_err();
            assert!(error.contains("task_agents with card_ids"), "{error}");
            assert!(error.contains("agents with agent_ids"), "{error}");
        }
    }

    #[test]
    fn parse_wait_request_contract() {
        let schema = ToolWait {
            config_path: String::new(),
        }
        .tool_description()
        .input_schema;
        assert_eq!(schema["required"], json!(["target"]));
        assert!(schema["properties"].get("description").is_none());
        let variants = schema["properties"]["target"]["oneOf"].as_array().unwrap();
        assert_eq!(
            variants[0]["required"],
            json!(["kind", "duration_ms", "description"])
        );
        let description = &variants[0]["properties"]["description"];
        assert_eq!(description["pattern"], "\\S");
        assert_eq!(description["minLength"], 1);
        assert_eq!(description["maxLength"], 80);
        let nonblank = regex::Regex::new(description["pattern"].as_str().unwrap()).unwrap();
        for (value, valid) in [("", false), (" \t\n", false), ("wait", true)] {
            assert_eq!(nonblank.is_match(value), valid);
        }
        for variant in &variants[1..] {
            assert!(variant["properties"].get("description").is_none());
            assert_eq!(variant["additionalProperties"], false);
        }
        for (nested, legacy, expected) in [
            (Some(json!(" wait ")), None, Ok("wait")),
            (None, Some(json!(" wait ")), Ok("wait")),
            (Some(json!(" wait ")), Some(json!("wait")), Ok("wait")),
            (None, None, Err("Missing required argument 'description'")),
            (
                Some(json!("")),
                None,
                Err("description must be a non-empty string"),
            ),
            (
                Some(json!(" \t\n")),
                None,
                Err("description must be a non-empty string"),
            ),
            (
                None,
                Some(json!(" \t\n")),
                Err("description must be a non-empty string"),
            ),
            (Some(json!(7)), None, Err("description must be a string")),
            (
                None,
                Some(json!(false)),
                Err("description must be a string"),
            ),
            (
                Some(json!("wait")),
                Some(json!(null)),
                Err("description must be a string"),
            ),
            (
                Some(json!("wait")),
                Some(json!("other")),
                Err("Conflicting target.description and top-level description"),
            ),
        ] {
            let mut target = json!({"kind":"duration", "duration_ms":100});
            if let Some(nested) = nested {
                target["description"] = nested;
            }
            let mut args = HashMap::from([("target".into(), target)]);
            if let Some(legacy) = legacy {
                args.insert("description".into(), legacy);
            }
            let actual = parse_wait_request(&args).map(|(kind, operation)| {
                assert_eq!(kind, "duration");
                operation["description"].as_str().unwrap().to_string()
            });
            assert_eq!(
                actual.as_ref().map(String::as_str).map_err(String::as_str),
                expected
            );
        }
        for target in [
            json!({"kind":"process", "process_id":"exec_test"}),
            json!({"kind":"agents", "agent_ids":["child"]}),
            json!({"kind":"task_agents"}),
        ] {
            let mut args = HashMap::from([("target".into(), target)]);
            args.insert("timeout_ms".into(), json!(30_000));
            let (_, operation) = parse_wait_request(&args).unwrap();
            assert!(!operation.contains_key("description"));
            assert_eq!(operation["timeout_ms"], 30_000);
            args.insert("push".into(), json!("append"));
            assert!(parse_wait_request(&args).is_err());
            args.remove("push");
            args.insert("description".into(), json!("wait"));
            assert!(parse_wait_request(&args).is_err());
            args.remove("description");
            args.get_mut("target").unwrap()["description"] = json!("wait");
            assert!(parse_wait_request(&args).is_err());
        }
        let mut args = HashMap::from([
            (
                "target".into(),
                json!({"kind":"duration", "duration_ms":100, "tick_interval_ms":5000, "description":"wait"}),
            ),
            ("push".into(), json!("when_idle")),
        ]);
        let (_, operation) = parse_wait_request(&args).unwrap();
        assert_eq!(operation["tick_interval_ms"], 5000);
        assert_eq!(operation["push"], "when_idle");
        args.insert("timeout_ms".into(), json!(100));
        assert!(parse_wait_request(&args).is_err());
    }
}
