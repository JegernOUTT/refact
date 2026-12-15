//! MCP integration records and settings helpers. Core keeps them because the Python tool's MCP
//! engine functions use them; the `manage_mcp` tool itself lives in `refact-tools` and re-exports
//! them.

use std::{sync::Arc, time::Duration};

use serde_json::{json, Value};

use crate::global_context::GlobalContext;
use crate::integrations::mcp::{
    integr_mcp_common, mcp_interactions, redaction,
    session_mcp::{MCPConnectionStatus, NativeMcpConnection, SessionMCP},
};
use crate::integrations::setting_up_integrations::{self as configs, IntegrationRecord};

pub fn identity(record: &IntegrationRecord) -> Option<(&str, &str)> {
    let name = record.integr_name.strip_prefix("mcp_")?;
    Some(
        ["http", "sse", "stdio"]
            .into_iter()
            .find_map(|t| name.strip_prefix(&format!("{t}_")).map(|n| (t, n)))
            .unwrap_or(("stdio", name)),
    )
}

pub fn scope(record: &IntegrationRecord) -> &str {
    if record.project_path.is_empty() {
        "global"
    } else {
        "project"
    }
}

pub async fn read_raw(path: &str) -> Result<Value, String> {
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|_| "Cannot read MCP config".to_string())?;
    serde_yaml::from_str(&text).map_err(|_| "Invalid MCP config YAML".into())
}

pub fn merge_settings(existing: &mut Value, patch: &Value, secret: bool) {
    if let (Some(dst), Some(src)) = (existing.as_object_mut(), patch.as_object()) {
        for (key, value) in src {
            let secret = secret || redaction::is_tool_secret_field(key);
            if secret && value.as_str() == Some("***") {
                continue;
            }
            merge_settings(dst.entry(key.clone()).or_insert(Value::Null), value, secret);
        }
    } else if !(secret && patch.as_str() == Some("***")) {
        *existing = patch.clone();
    }
}

pub fn collect_sensitive(value: &Value, secret: bool, values: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                collect_sensitive(
                    value,
                    secret || redaction::is_tool_secret_field(key),
                    values,
                );
            }
        }
        Value::Array(items) => {
            for value in items {
                collect_sensitive(value, secret, values);
            }
        }
        Value::String(s) if secret => values.push(s.clone()),
        _ => {}
    }
}

pub fn substitutions(raw: &Value, substituted: &Value, values: &mut Vec<String>) {
    match raw {
        Value::Object(map) => {
            for (k, v) in map {
                substitutions(v, &substituted[k], values);
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                substitutions(v, &substituted[i], values);
            }
        }
        Value::String(s) if s.contains('$') => {
            if let Some(s) = substituted.as_str() {
                values.push(s.to_owned());
            }
        }
        _ => {}
    }
}

pub fn sanitize(value: &mut Value, sensitive: &[String]) {
    redaction::redact_tool_secrets(value);
    fn walk(value: &mut Value, sensitive: &[String]) {
        match value {
            Value::Object(map) => {
                for value in map.values_mut() {
                    walk(value, sensitive);
                }
            }
            Value::Array(items) => {
                for value in items {
                    walk(value, sensitive);
                }
            }
            Value::String(s) => {
                *s = redaction::scrub_text(s, sensitive).replace(redaction::REDACTED, "***")
            }
            _ => {}
        }
    }
    walk(value, sensitive);
}

pub async fn entry(
    gcx: Arc<GlobalContext>,
    record: &IntegrationRecord,
    details: bool,
    lines: Option<usize>,
) -> Result<Value, String> {
    let (transport, name) = identity(record).ok_or("Not an MCP server")?;
    let raw = read_raw(&record.integr_config_path).await?;
    let mut sensitive = Vec::new();
    sensitive.extend(
        configs::get_vars_for_replacements(gcx.clone(), &mut Vec::new())
            .await
            .into_values(),
    );
    collect_sensitive(&record.config_unparsed, false, &mut sensitive);
    collect_sensitive(&raw, false, &mut sensitive);
    substitutions(&raw, &record.config_unparsed, &mut sensitive);
    let mut result = json!({"name":name,"transport":transport,"scope":scope(record),
        "config_path":record.integr_config_path,"privacy_destination":mcp_interactions::server_name_from_config_path(&record.integr_config_path),
        "status":"disabled","tools":0,"auth_status":"not_applicable"});
    let session = gcx
        .integration_sessions
        .lock()
        .await
        .get(&record.integr_config_path)
        .cloned();
    if let Some(session) = session {
        let mut locked = session.lock().await;
        if let Some(mcp) = locked.as_any_mut().downcast_mut::<SessionMCP>() {
            collect_sensitive(&mcp.launched_cfg, false, &mut sensitive);
            result["status"] = json!(match &mcp.connection_status {
                MCPConnectionStatus::Connected => "connected".into(),
                MCPConnectionStatus::Connecting => "connecting".into(),
                MCPConnectionStatus::Reconnecting {
                    attempt,
                } => format!(
                    "reconnecting attempt {attempt}, next try in {}s",
                    integr_mcp_common::mcp_next_retry_in_secs(&record.integr_config_path)
                        .unwrap_or(0)
                ),
                MCPConnectionStatus::Failed {
                    message,
                } => format!("failed: {message}"),
                MCPConnectionStatus::NeedsAuth => "needs authentication".into(),
                MCPConnectionStatus::Disconnected => "failed: disconnected".into(),
            });
            result["tools"] = json!(mcp.mcp_tools.len());
            result["auth_status"] = serde_json::to_value(&mcp.auth_status).unwrap_or(Value::Null);
            if details {
                result["tool_names"] = json!(mcp
                    .mcp_tools
                    .iter()
                    .take(100)
                    .map(|t| t.name.to_string())
                    .collect::<Vec<_>>());
            }
            if let Some(lines) = lines {
                if let Some(path) = &mcp.stderr_file_path {
                    let _ = crate::integrations::mcp::session_mcp::update_logs_from_stderr(
                        path,
                        mcp.stderr_cursor.clone(),
                        mcp.logs.clone(),
                    )
                    .await;
                }
                let logs = mcp.logs.lock().await;
                result["logs"] = json!(logs
                    .iter()
                    .skip(logs.len().saturating_sub(lines))
                    .collect::<Vec<_>>());
            }
        }
    } else if lines.is_some() {
        result["logs"] = json!([]);
    }
    if !record.on_your_laptop && !record.when_isolated {
        result["status"] = json!("disabled");
    }
    if details {
        result["settings"] = raw;
    }
    sanitize(&mut result, &sensitive);
    Ok(result)
}

pub async fn wait_for_server(
    gcx: Arc<GlobalContext>,
    record: &IntegrationRecord,
    seconds: u64,
    abort: tokio_util::sync::CancellationToken,
) -> Result<Value, String> {
    let watch_connection = async {
        loop {
            if !record.on_your_laptop && !record.when_isolated {
                return;
            }
            let session = gcx
                .integration_sessions
                .lock()
                .await
                .get(&record.integr_config_path)
                .cloned();
            let Some(session) = session else {
                return;
            };
            let mut watch = {
                let mut session = session.lock().await;
                let Some(mcp) = session.as_any_mut().downcast_mut::<SessionMCP>() else {
                    return;
                };
                if !matches!(
                    mcp.connection_status,
                    MCPConnectionStatus::Connecting | MCPConnectionStatus::Reconnecting { .. }
                ) {
                    return;
                }
                mcp.subscribe_native_status()
            };
            let Some(watch) = watch.as_mut() else {
                return std::future::pending::<()>().await;
            };
            while matches!(
                watch.borrow_and_update().connection,
                NativeMcpConnection::Connecting | NativeMcpConnection::Reconnecting
            ) {
                if watch.changed().await.is_err() {
                    break;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = gcx.shutdown.cancelled() => return Err("manage_mcp wait aborted".into()),
        _ = abort.cancelled() => return Err("manage_mcp wait aborted".into()),
        _ = tokio::time::sleep(Duration::from_secs(seconds)) => {},
        _ = watch_connection => {},
    }
    entry(gcx, record, false, None).await
}

pub async fn allowed(gcx: Arc<GlobalContext>, model: &str, path: &str) -> Result<(), String> {
    if super::tools_list::mcp_config_allowed_for_model(gcx, model, path).await {
        Ok(())
    } else {
        Err("MCP server is not allowed for this model provider".into())
    }
}

pub fn resolve<'a>(
    records: &'a [IntegrationRecord],
    name: &str,
    requested_scope: Option<&str>,
) -> Result<&'a IntegrationRecord, String> {
    let matches: Vec<_> = records
        .iter()
        .filter(|r| {
            identity(r).is_some_and(|(_, n)| n == name)
                && requested_scope.map_or(true, |s| scope(r) == s)
        })
        .collect();
    match matches.as_slice() {
        [record] => Ok(record),
        [] => Err(format!(
            "Unknown MCP server. Known names: {}",
            records
                .iter()
                .filter_map(|r| identity(r).map(|(_, n)| n))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        _ => Err("Ambiguous MCP name; specify scope for remove, or use a unique short name".into()),
    }
}

/// Installed MCP configs, deduplicated by path, that the model's provider may use.
pub async fn mcp_records_for_model(gcx: Arc<GlobalContext>, model: &str) -> Vec<IntegrationRecord> {
    let all = configs::integrations_all(gcx.clone(), false)
        .await
        .integrations;
    let mut records = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for record in all
        .into_iter()
        .filter(|r| r.integr_config_exists && identity(r).is_some())
    {
        if !seen.insert(record.integr_config_path.clone()) {
            continue;
        }
        if allowed(gcx.clone(), model, &record.integr_config_path)
            .await
            .is_ok()
        {
            records.push(record);
        }
    }
    records
}
