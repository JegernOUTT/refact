#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct GlobOutput {
    pub paths: Vec<String>,
    pub truncated: bool,
}

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use glob::{MatchOptions, Pattern};
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::files_correction::shortify_paths;
use crate::files_in_workspace::{
    check_file_privacy_for_read_preparation_with_context, prepare_file_read_context,
};
use crate::postprocessing::pp_command_output::OutputFilter;
use crate::tools::scope_utils::{
    filter_filename_candidates, format_scope_notices,
    resolve_scope_with_execution_scope_limited_for_model_context, validate_scope_files,
};
use crate::tools::tools_description::{
    json_schema_from_params, Tool, ToolDesc, ToolSource, ToolSourceType,
};

pub struct ToolGlob {
    pub config_path: String,
}

const DEFAULT_MAX_RESULTS: usize = usize::MAX;
const MAX_GLOB_CANDIDATE_ENTRIES: usize = 20_000;

const ABORTED_ERROR: &str = "⚠️ glob aborted before completion (cancelled by caller).";

fn glob_match_options() -> MatchOptions {
    MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    }
}

#[cfg(windows)]
fn normalize_glob_separators(path: &str) -> std::borrow::Cow<'_, str> {
    if path.contains('\\') {
        std::borrow::Cow::Owned(path.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

#[cfg(not(windows))]
fn normalize_glob_separators(path: &str) -> std::borrow::Cow<'_, str> {
    std::borrow::Cow::Borrowed(path)
}

fn path_matches_glob(pattern: &Pattern, path: &str, opts: &MatchOptions) -> bool {
    let normalized = normalize_glob_separators(path);
    let mut remainder = normalized.as_ref();
    if pattern.matches_with(remainder, *opts) {
        return true;
    }
    while let Some(idx) = remainder.find('/') {
        remainder = &remainder[idx + 1..];
        if pattern.matches_with(remainder, *opts) {
            return true;
        }
    }
    false
}

#[derive(Debug)]
struct GlobOutcome {
    matches: Vec<String>,
    total_matched: usize,
    truncated: bool,
}

fn run_glob(
    pattern: &Pattern,
    files_in_scope: &[String],
    max_results: usize,
    allows_path: impl Fn(&str) -> bool,
    abort_flag: &AtomicBool,
) -> Result<GlobOutcome, String> {
    let opts = glob_match_options();
    let mut matches: Vec<String> = Vec::new();

    for (idx, path) in files_in_scope.iter().enumerate() {
        if (idx & 0x3FF) == 0 && abort_flag.load(Ordering::Relaxed) {
            return Err(ABORTED_ERROR.to_string());
        }
        if !path_matches_glob(pattern, path, &opts) {
            continue;
        }
        if !allows_path(path) {
            continue;
        }
        matches.push(path.clone());
    }

    matches.sort();

    let total_matched = matches.len();
    let truncated = total_matched > max_results;
    if truncated {
        matches.truncate(max_results);
    }

    Ok(GlobOutcome {
        matches,
        total_matched,
        truncated,
    })
}

fn parse_max_results(args: &HashMap<String, Value>) -> Result<usize, String> {
    let value = match args.get("max_results") {
        None | Some(Value::Null) => return Ok(DEFAULT_MAX_RESULTS),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| "argument `max_results` must be a non-negative integer".to_string())?,
        Some(Value::String(s)) if s.trim().is_empty() => return Ok(DEFAULT_MAX_RESULTS),
        Some(Value::String(s)) => s
            .trim()
            .parse::<usize>()
            .map_err(|_| "argument `max_results` must be a non-negative integer".to_string())?,
        Some(v) => return Err(format!("argument `max_results` is not an integer: {:?}", v)),
    };
    Ok(value.max(1))
}

#[async_trait]
impl Tool for ToolGlob {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "glob".to_string(),
            display_name: "Glob".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: true,
            description: "Find files whose PATHS match a glob pattern (e.g. `src/**/*.rs`, `*.toml`). Matches file paths only — it never opens or reads file contents. Use `regex_search` when you need to search inside files.".to_string(),
            input_schema: json_schema_from_params(
                &[
                    ("pattern", "string", "Glob pattern to match file paths, e.g. `**/*.rs`, `src/**/mod.rs`, `*.toml`. `*` matches within a path segment, `**` matches across directories."),
                    ("path", "string", "Optional scope: 'workspace' (default) for the whole workspace, 'dir/subdir/' (trailing slash) for a directory, or 'dir/file.ext' for a single file."),
                    ("max_results", "integer", "Optional maximum number of paths to return (default: all matches)."),
                ],
                &["pattern"],
            ),
            output_schema: Some(refact_tool_api::tool_output::output_schema_for::<GlobOutput>()),
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let pattern_str = match args.get("pattern") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
            Some(Value::String(_)) | None => {
                return Err("Missing argument `pattern` in the `glob()` call.".to_string())
            }
            Some(v) => return Err(format!("argument `pattern` is not a string: {:?}", v)),
        };

        let scope = match args.get("path") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
            None | Some(Value::Null) | Some(Value::String(_)) => "workspace".to_string(),
            Some(v) => return Err(format!("argument `path` is not a string: {:?}", v)),
        };

        let max_results = parse_max_results(args)?;

        let pattern = Pattern::new(&pattern_str)
            .map_err(|e| format!("⚠️ Invalid glob pattern '{}': {}. 💡 Use `**` to match across directories and `*` within a segment.", pattern_str, e))?;

        let (gcx, execution_scope, abort_flag, model) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.app.gcx.clone(),
                cgcx.execution_scope.clone(),
                cgcx.abort_flag.clone(),
                cgcx.current_model.clone(),
            )
        };

        if abort_flag.load(Ordering::Relaxed) {
            return Err(ABORTED_ERROR.to_string());
        }

        let scoped_files = resolve_scope_with_execution_scope_limited_for_model_context(
            gcx.clone(),
            execution_scope.as_ref(),
            &scope,
            MAX_GLOB_CANDIDATE_ENTRIES,
            Some(&abort_flag),
        )
        .await?;
        let read_context = prepare_file_read_context(gcx.clone()).await;
        let mut files_in_scope = validate_scope_files(scoped_files.files, &scope)?;
        let had_search_candidates = !files_in_scope.is_empty();
        filter_filename_candidates(&mut files_in_scope, &gcx, &model, |path| Path::new(path));
        let outcome = run_glob(
            &pattern,
            &files_in_scope,
            max_results,
            |path| {
                check_file_privacy_for_read_preparation_with_context(&read_context, Path::new(path))
                    .is_ok()
            },
            &abort_flag,
        )?;

        let mut content = if had_search_candidates && files_in_scope.is_empty() {
            String::new()
        } else {
            format_scope_notices(&scoped_files.notices)
        };
        content.push_str(&format!("Glob matches for pattern '{}':\n", pattern_str));

        if outcome.matches.is_empty() {
            content.push_str("  No files matched.\n");
            content.push_str("💡 Try a broader pattern (e.g. `**/*.rs`) or scope 'workspace'.\n");
        } else {
            let short_paths = shortify_paths(gcx.clone(), &outcome.matches).await;
            for (idx, path) in outcome.matches.iter().enumerate() {
                let display = short_paths.get(idx).unwrap_or(path);
                content.push_str(&format!("  {}\n", display));
            }
            if outcome.truncated {
                content.push_str(&format!(
                    "\n⚠️ Showing {} of {} matched paths (truncated). Raise max_results or narrow the pattern/scope for more.\n",
                    outcome.matches.len(),
                    outcome.total_matched
                ));
            }
        }

        let mut tool_message = ChatMessage {
            role: "tool".to_string(),
            content: ChatContent::SimpleText(content),
            tool_calls: None,
            tool_call_id: tool_call_id.clone(),
            output_filter: Some(OutputFilter::no_limits()),
            ..Default::default()
        };
        tool_message.extra.insert(
            refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
            serde_json::to_value(GlobOutput {
                paths: outcome.matches.clone(),
                truncated: outcome.truncated || !scoped_files.notices.is_empty(),
            })
            .unwrap(),
        );
        let results = vec![ContextEnum::ChatMessage(tool_message)];

        Ok((false, results))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicBool;

    fn pat(p: &str) -> Pattern {
        Pattern::new(p).unwrap()
    }

    #[test]
    fn glob_returns_every_path_by_default_and_honors_requested_count() {
        let files = (0..1002)
            .map(|n| format!("/scope/{n:04}.rs"))
            .collect::<Vec<_>>();
        let mut args = HashMap::new();
        for expected in [1002, 1001] {
            let outcome = run_glob(
                &pat("**/*.rs"),
                &files,
                parse_max_results(&args).unwrap(),
                |_| true,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(outcome.matches, files[..expected]);
            assert_eq!(outcome.truncated, expected < files.len());
            args.insert("max_results".into(), Value::from(1001));
        }
    }

    #[test]
    fn privacy_blocks_paths_from_output() {
        let privacy = Arc::new(crate::privacy::PrivacySettings {
            privacy_rules: crate::privacy::FilePrivacySettings {
                only_send_to_servers_I_control: Vec::new(),
                blocked: vec!["**/*.pem".to_string()],
            },
            loaded_ts: u64::MAX / 2,
        });
        let files = vec![
            "/scope/keep.rs".to_string(),
            "/scope/secret.pem".to_string(),
        ];
        let outcome = run_glob(
            &pat("**/*"),
            &files,
            100,
            |path| {
                crate::privacy::check_file_privacy_for_read_preparation(
                    privacy.clone(),
                    Path::new(path),
                )
                .is_ok()
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(outcome.matches.contains(&"/scope/keep.rs".to_string()));
        assert!(
            !outcome.matches.iter().any(|p| p.ends_with(".pem")),
            "privacy-blocked path must be excluded from glob output"
        );
    }
}
