use std::collections::HashMap;
use std::sync::Arc;
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};

// moved to crate::host::log_files
pub use crate::host::log_files::{
    is_log_candidate, log_tail_truncation_notice, read_bounded_log_tail,
    read_bounded_log_tail_with_notice, read_log_content_with_notice, redact_sensitive,
    resolve_log_dir, BoundedLogTail,
};

const MAX_LINES: usize = 500;
const DEFAULT_LINES: usize = 50;

pub struct ToolBuddyGetLogs {
    pub config_path: String,
}

#[async_trait]
impl Tool for ToolBuddyGetLogs {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "buddy_get_logs".to_string(),
            display_name: "Buddy Get Logs".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Read recent refact-lsp log lines. Sensitive data (API keys, tokens) is redacted. Useful for diagnosing errors and understanding what the engine is doing.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "number",
                        "description": "Number of recent lines to return. Default: 50, max: 500."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Optional regex filter — only lines matching this pattern are returned."
                    },
                    "errors_only": {
                        "type": "boolean",
                        "description": "If true, only return ERROR and WARN lines. Default: false."
                    }
                },
                "required": []
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let lines_req = args
            .get("lines")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_LINES as u64) as usize;
        let line_limit = lines_req.min(MAX_LINES);
        let filter_pat = args
            .get("filter")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let errors_only = args
            .get("errors_only")
            .and_then(refact_tool_api::coerce_bool)
            .unwrap_or(false);

        let filter_re = match &filter_pat {
            Some(pat) => {
                Some(regex::Regex::new(pat).map_err(|e| format!("invalid filter regex: {}", e))?)
            }
            None => None,
        };

        let gcx = ccx.lock().await.app.gcx.clone();
        let (logs_to_file, cache_dir) = {
            let lock = gcx.clone();
            (lock.cmdline.logs_to_file.clone(), lock.cache_dir.clone())
        };

        let log_path = if !logs_to_file.as_os_str().is_empty() {
            logs_to_file
        } else {
            resolve_log_dir(&cache_dir)
        };

        let log_tail = read_log_content_with_notice(&log_path).await?;
        let log_content = log_tail.text;
        let tail_notice = log_tail.notice;

        let filtered: Vec<&str> = log_content
            .lines()
            .filter(|line| {
                if errors_only && !line.contains("ERROR") && !line.contains("WARN") {
                    return false;
                }
                if let Some(re) = &filter_re {
                    return re.is_match(line);
                }
                true
            })
            .collect();

        let tail: Vec<String> = filtered
            .iter()
            .rev()
            .take(line_limit)
            .rev()
            .map(|l| redact_sensitive(l))
            .collect();

        let mut output = if tail.is_empty() {
            "No log lines found matching the criteria.".to_string()
        } else {
            format!(
                "Log lines ({} shown, redacted):\n{}",
                tail.len(),
                tail.join("\n")
            )
        };
        if let Some(notice) = tail_notice {
            output = format!("{}\n\n{}", notice, output);
        }

        Ok((
            false,
            vec![ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(output),
                tool_calls: None,
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            })],
        ))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}
