use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};

const MAX_LINES: usize = 500;
const DEFAULT_LINES: usize = 50;

pub(crate) fn log_tail_truncation_notice(
    shown_bytes: u64,
    total_bytes: u64,
    limit: usize,
) -> String {
    format!(
        "⚠️ showing the last {} of {} log bytes (limit: get_logs_max_tail_bytes = {}). 💡 Raise get_logs_max_tail_bytes in trajectory settings to read more of the log.",
        shown_bytes, total_bytes, limit
    )
}

static REDACT_PATTERNS: LazyLock<[regex::Regex; 4]> = LazyLock::new(|| {
    [
        r"sk-[a-zA-Z0-9]{20,}",
        r"Bearer [^\s]+",
        r"api[_-]?key[=:]\s*[^\s,]+",
        r"token[=:]\s*[^\s,]+",
    ]
    .map(|pattern| regex::Regex::new(pattern).expect("valid log redaction regex"))
});

pub(crate) fn redact_sensitive(line: &str) -> String {
    // Use the shared Buddy secret redactor first (covers ghp_/glpat-/Authorization/password/
    // aws keys/etc.), then apply the local log-specific patterns on top so nothing regresses.
    let mut result = crate::buddy::actor::redact_sensitive(line);
    for re in REDACT_PATTERNS.iter() {
        if let Cow::Owned(redacted) = re.replace_all(&result, "[REDACTED]") {
            result = redacted;
        }
    }
    result
}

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

pub fn is_log_candidate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".log")
        || lower.contains("refact")
        || lower.starts_with("rustbinary")
        || crate::daemon::paths::is_project_worker_log_name(&lower)
}

fn dir_has_log_candidate(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|entry| {
            let path = entry.path();
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(is_log_candidate)
                    .unwrap_or(false)
        })
}

fn dir_has_worker_log(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|entry| {
            let path = entry.path();
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| {
                        let lower = name.to_ascii_lowercase();
                        lower.starts_with("worker-") && lower.ends_with(".log")
                            || crate::daemon::paths::is_project_worker_log_name(&lower)
                    })
                    .unwrap_or(false)
        })
}

/// Prefer active daemon worker logs, then their recognized rotations, then classic engine logs.
fn log_tier(path: &std::path::Path) -> u8 {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_owned_worker_log = crate::daemon::paths::is_project_worker_log_name(&name);
    if name.starts_with("worker-") || (is_owned_worker_log && name.ends_with(".log")) {
        4
    } else if is_owned_worker_log {
        3
    } else if name.starts_with("rustbinary") {
        2
    } else {
        1
    }
}

pub fn resolve_log_dir(cache_dir: &std::path::Path) -> std::path::PathBuf {
    let daemon = cache_dir.join("daemon").join("logs");
    // Prefer the daemon worker-log layout only when it contains a worker log, so a
    // stray non-worker file in daemon/logs does not shadow the classic engine log. If the
    // daemon dir has candidates but the classic dir is empty, still prefer daemon.
    if dir_has_worker_log(&daemon)
        || (dir_has_log_candidate(&daemon) && !dir_has_log_candidate(&cache_dir.join("logs")))
    {
        daemon
    } else {
        cache_dir.join("logs")
    }
}

pub(crate) struct BoundedLogTail {
    pub text: String,
    pub notice: Option<String>,
}

pub(crate) async fn read_bounded_log_tail_with_notice(
    log_path: &std::path::Path,
) -> Result<BoundedLogTail, String> {
    let limit = crate::runtime_settings::current().get_logs_max_tail_bytes;
    let file = tokio::fs::File::open(log_path)
        .await
        .map_err(|e| format!("failed to read log file {:?}: {}", log_path, e))?;
    let len = file
        .metadata()
        .await
        .map_err(|e| format!("failed to stat log file {:?}: {}", log_path, e))?
        .len();
    read_log_tail_snapshot(file, log_path, len, limit).await
}

async fn read_log_tail_snapshot(
    mut file: tokio::fs::File,
    log_path: &std::path::Path,
    len: u64,
    limit: usize,
) -> Result<BoundedLogTail, String> {
    let start = len.saturating_sub(limit as u64);
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|e| format!("failed to seek log file {:?}: {}", log_path, e))?;
    let mut bytes = Vec::new();
    file.take(len - start)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("failed to read log file {:?}: {}", log_path, e))?;
    let visible = if start > 0 {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(&[][..], |newline| &bytes[newline + 1..])
    } else {
        &bytes[..]
    };
    let notice = if start > 0 {
        Some(log_tail_truncation_notice(visible.len() as u64, len, limit))
    } else {
        None
    };
    Ok(BoundedLogTail {
        text: String::from_utf8_lossy(visible).into_owned(),
        notice,
    })
}

pub(crate) async fn read_bounded_log_tail(log_path: &std::path::Path) -> Result<String, String> {
    Ok(read_bounded_log_tail_with_notice(log_path).await?.text)
}

pub(crate) async fn read_log_content_with_notice(
    log_path: &std::path::Path,
) -> Result<BoundedLogTail, String> {
    if log_path.is_file() {
        return read_bounded_log_tail_with_notice(log_path).await;
    }

    if log_path.is_dir() {
        let mut entries = tokio::fs::read_dir(log_path)
            .await
            .map_err(|e| format!("failed to read logs dir {:?}: {}", log_path, e))?;

        let mut files: Vec<(std::path::PathBuf, std::time::SystemTime)> = vec![];
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let is_candidate = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(is_log_candidate)
                .unwrap_or(false);
            if !is_candidate {
                continue;
            }
            if let Ok(meta) = tokio::fs::metadata(&path).await {
                if meta.is_file() {
                    if let Ok(modified) = meta.modified() {
                        files.push((path, modified));
                    }
                }
            }
        }

        files.sort_by(|a, b| {
            log_tier(&b.0)
                .cmp(&log_tier(&a.0))
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });

        if let Some((newest, _)) = files.first() {
            return read_bounded_log_tail_with_notice(newest).await;
        }
    }

    Err(format!("no log file found at {:?}", log_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::settings_guard::SettingsGuard;
    use serial_test::serial;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn diagnostics_find_owned_worker_logs_and_rotations_without_losing_legacy() {
        let cache = tempfile::tempdir().unwrap();
        let classic = cache.path().join("logs");
        let daemon = cache.path().join("daemon");
        let logs = daemon.join("logs");
        let active = crate::daemon::paths::project_worker_log_path(&daemon, "id", cache.path());
        let rotation = logs.join(format!(
            "{}.1",
            active.file_name().unwrap().to_str().unwrap()
        ));
        let legacy = logs.join("worker-legacy.log");
        std::fs::create_dir_all(&classic).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(classic.join("rustbinary.log"), "classic\n").unwrap();
        std::fs::write(logs.join("daemon.log"), "daemon\n").unwrap();
        assert_eq!(resolve_log_dir(cache.path()), classic);
        std::fs::write(&rotation, "rotated\n").unwrap();
        assert_eq!(resolve_log_dir(cache.path()), logs);
        assert_eq!(
            read_log_content_with_notice(&logs).await.unwrap().text,
            "rotated\n"
        );
        std::fs::write(&legacy, "legacy\n").unwrap();
        assert_eq!(
            read_log_content_with_notice(&logs).await.unwrap().text,
            "legacy\n"
        );
        std::fs::remove_file(&legacy).unwrap();
        std::fs::write(&active, "owned\n").unwrap();
        assert_eq!(
            read_log_content_with_notice(&logs).await.unwrap().text,
            "owned\n"
        );
    }

    #[test]
    fn test_buddy_get_logs_redaction() {
        let line = "connecting with api_key=sk-abc123defgh456ijklmn and Bearer mytoken123";
        let redacted = redact_sensitive(line);
        assert!(!redacted.contains("sk-abc123defgh456ijklmn"));
        assert!(!redacted.contains("mytoken123"));
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn log_redaction_keeps_shared_and_local_patterns_in_order() {
        assert_eq!(
            redact_sensitive(
                "INFO custom_apikey:local-key customtoken=local-token Bearer sample,tail password = shared-secret"
            ),
            "INFO custom_[REDACTED] custom[REDACTED] [REDACTED] password=[REDACTED]"
        );
    }

    #[tokio::test]
    async fn log_tail_snapshot_ignores_appends_until_the_next_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.log");
        let content = "old-line\nrecent\n";
        tokio::fs::write(&path, content).await.unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let len = file.metadata().await.unwrap().len();
        let mut writer = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .await
            .unwrap();
        writer.write_all(b"more-than-the-limit\nnew\n").await.unwrap();
        writer.flush().await.unwrap();

        let tail = read_log_tail_snapshot(file, &path, len, 10).await.unwrap();
        assert_eq!(tail.text, "recent\n");
        assert_eq!(tail.notice, Some(log_tail_truncation_notice(7, len, 10)));

        let file = tokio::fs::File::open(&path).await.unwrap();
        let len = file.metadata().await.unwrap().len();
        let tail = read_log_tail_snapshot(file, &path, len, 10).await.unwrap();
        assert_eq!(tail.text, "new\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn log_tail_snapshot_reads_the_opened_file_during_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.log");
        tokio::fs::write(&path, "before rotation\n").await.unwrap();
        let old_file = tokio::fs::File::open(&path).await.unwrap();
        let old_len = old_file.metadata().await.unwrap().len();
        tokio::fs::rename(&path, dir.path().join("engine.log.1"))
            .await
            .unwrap();
        tokio::fs::write(&path, "after rotation").await.unwrap();

        let old = read_log_tail_snapshot(old_file, &path, old_len, 32).await.unwrap();
        assert_eq!(old.text, "before rotation\n");
        assert!(old.notice.is_none());
        let new = read_bounded_log_tail_with_notice(&path).await.unwrap();
        assert_eq!(new.text, "after rotation");
        assert!(new.notice.is_none());
    }

    #[tokio::test]
    async fn log_tail_snapshot_does_not_show_a_secret_suffix_without_its_label() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine.log");
        tokio::fs::write(&path, "token=example-secret").await.unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let len = file.metadata().await.unwrap().len();

        let tail = read_log_tail_snapshot(file, &path, len, 8).await.unwrap();
        assert!(tail.text.is_empty());
        assert_eq!(tail.notice, Some(log_tail_truncation_notice(0, len, 8)));
    }

    #[tokio::test]
    #[serial(runtime_settings)]
    async fn get_logs_tail_bytes_setting_changes_bytes_read_and_notice() {
        let _guard = SettingsGuard::install(|settings| {
            settings.get_logs_max_tail_bytes = 4_096;
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rustbinary.2026-07-01");
        let content = format!("old-start\n{}\nrecent-tail", "x".repeat(20_000));
        let total = content.len();
        tokio::fs::write(&path, content).await.unwrap();

        let tail = read_bounded_log_tail_with_notice(&path).await.unwrap();

        assert!(
            tail.text.len() <= 4_096,
            "tail {} bytes exceeds installed cap",
            tail.text.len()
        );
        assert!(!tail.text.contains("old-start"));
        assert!(tail.text.contains("recent-tail"));
        let notice = tail.notice.expect("expected a truncation notice");
        assert!(
            notice.contains(&format!("of {} log bytes", total))
                && notice.contains("get_logs_max_tail_bytes = 4096"),
            "expected a quantified log-tail notice, got: {}",
            notice
        );
    }
}
