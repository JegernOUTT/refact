#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct RegexSearchOutput {
    pub matches: Vec<RegexMatchOutput>,
    pub files_matched: usize,
    pub total_matches: usize,
    pub truncated: bool,
}
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct RegexMatchOutput {
    pub path: String,
    pub line: usize,
    pub text: String,
}

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use itertools::Itertools;
use regex::Regex;
use serde_json::Value;
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::{vec_context_file_to_context_tools, AtCommandsContext};
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum, ContextFile};
use crate::postprocessing::pp_command_output::OutputFilter;
use crate::files_correction::shortify_paths;
use crate::files_in_workspace::{
    check_file_privacy_for_read_preparation_with_context,
    get_file_text_from_memory_or_disk_for_model_context_with_context,
    prepare_model_file_read_context, FileReadContext,
};
use crate::global_context::GlobalContext;
use crate::tools::scope_utils::{
    filter_filename_candidates, format_scope_notices,
    resolve_scope_with_execution_scope_limited_for_model_context, validate_scope_files,
};
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, json_schema_from_params,
};
use crate::knowledge_index::format_related_memories_section;
use crate::tools::native_enrichment::{workspace_roots, NativeReferences};

pub struct ToolRegexSearch {
    pub config_path: String,
}

const DEFAULT_CONTEXT_LINES: usize = 5;
const MAX_SEARCH_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SEARCH_CANDIDATE_ENTRIES: usize = 20_000;

const ABORTED_ERROR: &str = "⚠️ search_pattern aborted before completion (cancelled by caller).";

#[derive(Clone, Debug)]
struct RegexMatch {
    file_name: String,
    match_line: usize,    // 1-based
    context_start: usize, // 1-based
    context_end_inclusive: usize,
    preview: String,
    text: String,
}

#[derive(Debug)]
struct RegexSearchOutcome {
    matches: Vec<RegexMatch>,
    files_scanned: usize,
    files_total: usize,
    stopped_early: bool,
}

fn format_preview(
    lines: &[&str],
    start_idx: usize,
    end_idx_exclusive: usize,
    match_line: usize,
) -> String {
    let mut out = String::new();
    for idx in start_idx..end_idx_exclusive {
        let lineno = idx + 1;
        let marker = if lineno == match_line { ">" } else { " " };
        if let Some(line) = lines.get(idx) {
            out.push_str(&format!("{marker}{lineno:>6} | {line}\n"));
        }
    }
    out.pop();
    out
}

async fn search_single_file(
    gcx: Arc<GlobalContext>,
    file_path: String,
    regex: &Regex,
    context_lines: usize,
    max_matches_per_file: usize,
    abort_flag: &AtomicBool,
    read_context: &FileReadContext,
) -> Vec<RegexMatch> {
    if abort_flag.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let file_path_buf = PathBuf::from(&file_path);
    let file_content = match get_file_text_from_memory_or_disk_for_model_context_with_context(
        gcx.clone(),
        &file_path_buf,
        read_context,
        Some(MAX_SEARCH_FILE_BYTES as usize),
    )
    .await
    {
        Ok(content) => content.to_string(),
        Err(_) => return Vec::new(),
    };

    let lines: Vec<&str> = file_content.lines().collect();
    let mut file_results = Vec::new();

    for (line_idx, line) in lines.iter().enumerate() {
        if (line_idx & 0x3FF) == 0 && abort_flag.load(Ordering::Relaxed) {
            break;
        }
        if regex.is_match(line) {
            let match_line = line_idx + 1;
            let context_start_idx = line_idx.saturating_sub(context_lines);
            let context_end_excl = (match_line.saturating_add(context_lines)).min(lines.len());
            let preview = format_preview(&lines, context_start_idx, context_end_excl, match_line);
            file_results.push(RegexMatch {
                file_name: file_path.clone(),
                match_line,
                context_start: context_start_idx + 1,
                context_end_inclusive: context_end_excl,
                preview,
                text: (*line).to_string(),
            });
            if file_results.len() > max_matches_per_file {
                break;
            }
        }
    }

    file_results
}

/// Maximum concurrent file reads to avoid overwhelming I/O
const MAX_CONCURRENT_FILE_READS: usize = 32;

async fn search_files_with_regex(
    gcx: Arc<GlobalContext>,
    pattern: &str,
    files_to_search: &[String],
    context_lines: usize,
    max_files: usize,
    max_matches_per_file: usize,
    max_total_matches: usize,
    abort_flag: Arc<AtomicBool>,
    read_context: Arc<FileReadContext>,
) -> Result<RegexSearchOutcome, String> {
    let regex = Regex::new(pattern).map_err(|e| format!("Invalid regex pattern: {}", e))?;
    let regex_arc = Arc::new(regex);

    if abort_flag.load(Ordering::Relaxed) {
        return Err(ABORTED_ERROR.to_string());
    }

    let mut ordered_files = files_to_search.to_vec();
    ordered_files.sort();
    let files_total = ordered_files.len();
    let mut matches = Vec::new();
    let mut files_scanned = 0;
    let mut files_matched = 0;
    let mut stopped_early = false;
    'batches: for batch in ordered_files.chunks(MAX_CONCURRENT_FILE_READS) {
        if abort_flag.load(Ordering::Relaxed) {
            return Err(ABORTED_ERROR.to_string());
        }

        let batch_results: Vec<Vec<RegexMatch>> = stream::iter(batch.iter().cloned())
            .map(|file_path| {
                let gcx_clone = gcx.clone();
                let regex_clone = regex_arc.clone();
                let abort_clone = abort_flag.clone();
                let read_context = read_context.clone();
                async move {
                    search_single_file(
                        gcx_clone,
                        file_path,
                        &regex_clone,
                        context_lines,
                        max_matches_per_file.min(max_total_matches),
                        &abort_clone,
                        &read_context,
                    )
                    .await
                }
            })
            .buffered(MAX_CONCURRENT_FILE_READS)
            .collect()
            .await;

        if abort_flag.load(Ordering::Relaxed) {
            return Err(ABORTED_ERROR.to_string());
        }
        for mut file_matches in batch_results {
            files_scanned += 1;
            if file_matches.is_empty() {
                continue;
            }
            if files_matched == max_files || matches.len() == max_total_matches {
                stopped_early = true;
                break 'batches;
            }
            files_matched += 1;
            let remaining = max_matches_per_file.min(max_total_matches - matches.len());
            if file_matches.len() > remaining {
                file_matches.truncate(remaining);
                stopped_early = true;
            }
            matches.extend(file_matches);
        }
    }

    matches.sort_by(|a, b| {
        a.file_name
            .cmp(&b.file_name)
            .then(a.match_line.cmp(&b.match_line))
    });
    Ok(RegexSearchOutcome {
        matches,
        files_scanned,
        files_total,
        stopped_early,
    })
}

fn path_depth(path: &str) -> usize {
    path.chars().filter(|&c| c == '/' || c == '\\').count()
}

fn parse_usize_arg(args: &HashMap<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        Some(Value::Number(n)) => {
            let value = n
                .as_u64()
                .ok_or_else(|| format!("argument `{}` must be a non-negative integer", key))?;
            let value =
                usize::try_from(value).map_err(|_| format!("argument `{}` is too large", key))?;
            Ok(Some(value))
        }
        Some(Value::String(s)) => s
            .parse::<usize>()
            .map(Some)
            .map_err(|_| format!("argument `{}` must be a non-negative integer", key)),
        Some(v) => Err(format!("argument `{}` is not an integer: {:?}", key, v)),
        None => Ok(None),
    }
}

#[async_trait]
impl Tool for ToolRegexSearch {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "search_pattern".to_string(),
            display_name: "Regex Search".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: true,
            description: "Search for text matches inside files using a regular expression pattern.".to_string(),
            input_schema: json_schema_from_params(&[("pattern", "string", "The regular expression used to search file contents. Use (?i) at the start for case-insensitive search."), ("scope", "string", "'workspace' to search all files in workspace, 'dir/subdir/' to search in files within a directory, 'dir/file.ext' to search in a single file."), ("context_lines", "integer", "Lines of context before/after each match (default: 5)."), ("max_files", "integer", "Optional maximum number of matching files."), ("max_matches_per_file", "integer", "Optional maximum matches per file."), ("max_total_matches", "integer", "Optional maximum total matches.")], &["pattern", "scope"]),
            output_schema: Some(refact_tool_api::tool_output::output_schema_for::<RegexSearchOutput>()),
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let pattern = match args.get("pattern") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => return Err(format!("argument `pattern` is not a string: {:?}", v)),
            None => {
                return Err("Missing argument `pattern` in the `search_pattern()` call.".to_string())
            }
        };

        let scope = match args.get("scope") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => return Err(format!("argument `scope` is not a string: {:?}", v)),
            None => {
                return Err("Missing argument `scope` in the search_pattern() call.".to_string())
            }
        };

        let context_lines =
            parse_usize_arg(args, "context_lines")?.unwrap_or(DEFAULT_CONTEXT_LINES);
        let max_files = parse_usize_arg(args, "max_files")?
            .unwrap_or(usize::MAX)
            .max(1);
        let max_matches_per_file = parse_usize_arg(args, "max_matches_per_file")?
            .unwrap_or(usize::MAX)
            .max(1);
        let max_total_matches = parse_usize_arg(args, "max_total_matches")?
            .unwrap_or(usize::MAX)
            .max(1);

        let (gcx, execution_scope, abort_flag, current_model, memory_reader) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.app.gcx.clone(),
                cgcx.execution_scope.clone(),
                cgcx.abort_flag.clone(),
                cgcx.current_model.clone(),
                crate::tools::tool_task_memory::related_memory_access_context(
                    cgcx.task_meta.as_ref(),
                ),
            )
        };
        let roots = workspace_roots(&gcx, execution_scope.as_ref());

        let scoped_files = resolve_scope_with_execution_scope_limited_for_model_context(
            gcx.clone(),
            execution_scope.as_ref(),
            &scope,
            MAX_SEARCH_CANDIDATE_ENTRIES,
            Some(&abort_flag),
        )
        .await?;
        let read_context =
            Arc::new(prepare_model_file_read_context(gcx.clone(), current_model.clone()).await);
        let mut files_in_scope = validate_scope_files(scoped_files.files, &scope)?
            .into_iter()
            .filter(|path| {
                check_file_privacy_for_read_preparation_with_context(
                    &read_context,
                    &PathBuf::from(path),
                )
                .is_ok()
            })
            .collect::<Vec<_>>();

        let had_search_candidates = !files_in_scope.is_empty();
        filter_filename_candidates(&mut files_in_scope, &gcx, &current_model, |path| {
            std::path::Path::new(path)
        });
        let mut all_content = if had_search_candidates && files_in_scope.is_empty() {
            String::new()
        } else {
            format_scope_notices(&scoped_files.notices)
        };
        let mut all_search_results = Vec::new();

        let regex = match Regex::new(&pattern) {
            Ok(r) => r,
            Err(e) => return Err(format!("⚠️ Invalid regex '{}': {}. 💡 Use (?i) for case-insensitive, escape special chars with \\", pattern, e)),
        };
        drop(regex);

        let search_outcome = search_files_with_regex(
            gcx.clone(),
            &pattern,
            &files_in_scope,
            context_lines,
            max_files,
            max_matches_per_file,
            max_total_matches,
            abort_flag.clone(),
            read_context,
        )
        .await?;
        let RegexSearchOutcome {
            matches: mut search_results,
            files_scanned,
            files_total,
            stopped_early,
        } = search_outcome;
        filter_filename_candidates(&mut search_results, &gcx, &current_model, |result| {
            std::path::Path::new(&result.file_name)
        });
        let mut references = NativeReferences::new();
        references.add_query(
            &pattern,
            search_results.len(),
            if search_results.is_empty() {
                "no_matches"
            } else {
                "matched"
            },
            "search_pattern",
        );
        if search_results.is_empty() {
            all_content.push_str(&format!(
                "\nNo matches found for pattern '{}' in {}. 💡 Try broader scope ('workspace'), a simpler pattern, or use (?i) for case-insensitive search.\n",
                pattern, scope
            ));
        } else {
            all_content.push_str("\nText matches inside files:\n");
            let mut file_results: HashMap<String, Vec<&RegexMatch>> = HashMap::new();
            search_results.iter().for_each(|rec| {
                file_results
                    .entry(rec.file_name.clone())
                    .or_insert(vec![])
                    .push(rec)
            });
            all_content.push_str(&format!(
                "Regex search results for pattern '{}':\n\nFound {} matches across {} files\n\n",
                pattern,
                search_results.len(),
                file_results.len()
            ));
            let mut paths: Vec<_> = file_results.keys().cloned().collect();
            paths.sort_by(|a, b| path_depth(a).cmp(&path_depth(b)).then(a.cmp(b)));
            let short_paths = shortify_paths(gcx.clone(), &paths).await;
            for (idx, file) in paths.iter().enumerate() {
                let short_path = short_paths.get(idx).unwrap_or(file);
                let matches = &file_results[file];
                all_content.push_str(&format!("{short_path}: ({} matches)\n", matches.len()));
                for m in matches {
                    all_content.push_str(&format!("    line {}\n", m.match_line));
                    for line in m.preview.lines() {
                        all_content.push_str("        ");
                        all_content.push_str(line);
                        all_content.push('\n');
                    }
                    all_content.push('\n');
                    all_search_results.push(ContextFile {
                        file_name: file.clone(),
                        file_content: String::new(),
                        line1: m.context_start,
                        line2: m.context_end_inclusive,
                        file_rev: None,
                        symbols: vec![],
                        gradient_type: 5,
                        usefulness: 100.0,
                        skip_pp: true,
                    });
                    references.add_path(
                        std::path::Path::new(file),
                        &roots,
                        m.context_start,
                        m.context_end_inclusive,
                        "match",
                        Some(1.0),
                        "search_pattern",
                    );
                }
                all_content.push('\n');
            }
        }

        if stopped_early {
            references.mark_truncated();
            all_content.push_str(&format!(
                "\n⚠️ Requested match limits omitted results ({} of {} files scanned). Raise or omit max_files, max_matches_per_file or max_total_matches for more results.\n",
                files_scanned, files_total
            ));
        }

        // Append related memories (short form) based on the matched file paths.
        let related_section = {
            let idx_arc = { gcx.knowledge_index.clone() };
            let idx_guard = idx_arc.lock().await;
            let matched_files: Vec<String> = all_search_results
                .iter()
                .map(|cf| cf.file_name.clone())
                .unique()
                .collect();
            let mut cards = idx_guard.related_for_files(&matched_files, 8);
            if cards.is_empty() {
                cards = idx_guard.related_for_related_files(&matched_files, 8);
            }
            cards.retain(|card| {
                crate::tools::tool_task_memory::memory_tags_visible_to_reader(
                    &card.tags,
                    &memory_reader,
                )
            });
            filter_filename_candidates(&mut cards, &gcx, &current_model, |card| {
                card.file_path.as_path()
            });
            cards.truncate(5);
            format_related_memories_section(&cards, &memory_reader)
        };

        let mut results = vec_context_file_to_context_tools(all_search_results);
        let mut tool_message = ChatMessage {
            role: "tool".to_string(),
            content: ChatContent::SimpleText(format!("{}{}", all_content, related_section)),
            tool_calls: None,
            tool_call_id: tool_call_id.clone(),
            output_filter: Some(OutputFilter::no_limits()),
            ..Default::default()
        };
        tool_message.extra.insert(
            refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
            serde_json::to_value(RegexSearchOutput {
                matches: search_results
                    .iter()
                    .map(|m| RegexMatchOutput {
                        path: m.file_name.clone(),
                        line: m.match_line,
                        text: m.text.clone(),
                    })
                    .collect(),
                files_matched: search_results
                    .iter()
                    .map(|m| &m.file_name)
                    .collect::<HashSet<_>>()
                    .len(),
                total_matches: search_results.len(),
                truncated: stopped_early || !scoped_files.notices.is_empty(),
            })
            .unwrap(),
        );
        references.attach(&mut tool_message);
        results.push(ContextEnum::ChatMessage(tool_message));

        Ok((false, results))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    async fn make_gcx() -> Arc<GlobalContext> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.privacy_settings.write().unwrap() = Arc::new(crate::privacy::PrivacySettings {
            privacy_rules: crate::privacy::FilePrivacySettings {
                only_send_to_servers_I_control: Vec::new(),
                blocked: Vec::new(),
            },
            loaded_ts: u64::MAX / 2,
        });
        gcx
    }

    async fn make_ccx(gcx: Arc<GlobalContext>) -> Arc<AMutex<AtCommandsContext>> {
        Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                crate::app_state::AppState::from_gcx(gcx).await,
                4096,
                20,
                false,
                vec![],
                "chat".to_string(),
                None,
                "model".to_string(),
                None,
                None,
            )
            .await,
        ))
    }

    #[tokio::test]
    async fn search_keeps_long_lines_and_all_matches_unless_requested() {
        let gcx = make_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::simplified(&fs::canonicalize(temp.path()).unwrap()).to_path_buf();
        let file = root.join("search.rs");
        let last = format!("needle {} end  ", "λ".repeat(5000));
        fs::write(&file, format!("{}{last}\n", "needle\n".repeat(201))).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        *gcx.documents_state.workspace_files.lock().unwrap() = vec![file];
        let ccx = make_ccx(gcx).await;
        let mut tool = ToolRegexSearch {
            config_path: String::new(),
        };
        let mut args = HashMap::from([
            ("scope".to_string(), Value::from("workspace")),
            ("pattern".to_string(), Value::from("needle")),
            ("context_lines".to_string(), Value::from(0)),
        ]);
        for (limit, expected, truncated) in [(None, 202, false), (Some(2), 2, true)] {
            if let Some(limit) = limit {
                args.insert("max_matches_per_file".into(), Value::from(limit));
            }
            let (_, results) = tool
                .tool_execute(ccx.clone(), &"search-call".into(), &args)
                .await
                .unwrap();
            let Some(ContextEnum::ChatMessage(message)) = results.last() else {
                panic!("missing search result");
            };
            let output = &message.extra[refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY];
            let text = message.content.content_text_only();
            assert_eq!(output["matches"].as_array().unwrap().len(), expected);
            assert_eq!(output["total_matches"], expected);
            assert_eq!(output["truncated"], truncated);
            assert_eq!(text.matches("    line ").count(), expected);
            assert_eq!(text.contains(&last), !truncated);
            if !truncated {
                assert_eq!(output["matches"][201]["text"], last);
            }
        }
    }

    #[tokio::test]
    async fn tool_execute_keeps_invalid_regex_and_path_as_errors() {
        let gcx = make_gcx().await;
        let temp = tempfile::Builder::new()
            .prefix("refact-regex-invalid-input-")
            .tempdir()
            .unwrap();
        let temp_root = dunce::simplified(&fs::canonicalize(temp.path()).unwrap()).to_path_buf();
        let file = temp_root.join("search.rs");
        fs::write(&file, "fn present() {}\n").unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![temp_root.clone()];
        *gcx.documents_state.workspace_files.lock().unwrap() = vec![file];
        let mut tool = ToolRegexSearch {
            config_path: String::new(),
        };
        let invalid_regex_args = HashMap::from_iter([
            ("pattern".to_string(), Value::String("[".to_string())),
            ("scope".to_string(), Value::String("workspace".to_string())),
        ]);

        let regex_error = tool
            .tool_execute(
                make_ccx(gcx.clone()).await,
                &"search-call".to_string(),
                &invalid_regex_args,
            )
            .await
            .unwrap_err();
        assert!(regex_error.contains("Invalid regex"), "{regex_error}");

        let missing_path = temp_root.join("missing.rs").to_string_lossy().to_string();
        let invalid_path_args = HashMap::from_iter([
            ("pattern".to_string(), Value::String("anything".to_string())),
            ("scope".to_string(), Value::String(missing_path)),
        ]);
        assert!(
            tool.tool_execute(
                make_ccx(gcx).await,
                &"search-call".to_string(),
                &invalid_path_args,
            )
            .await
            .is_err(),
            "invalid path must remain a tool error"
        );
    }

    #[tokio::test]
    async fn search_files_with_regex_aborts_promptly() {
        let gcx = make_gcx().await;
        let temp = tempfile::Builder::new()
            .prefix("refact-regex-abort-batch-")
            .tempdir()
            .unwrap();
        let mut files = Vec::new();
        for i in 0..8 {
            let file = temp.path().join(format!("file_{i}.rs"));
            fs::write(&file, format!("needle in file {i}\n")).unwrap();
            files.push(file.to_string_lossy().to_string());
        }

        let abort = Arc::new(AtomicBool::new(true));
        let read_context =
            Arc::new(crate::files_in_workspace::prepare_file_read_context(gcx.clone()).await);
        let result =
            search_files_with_regex(gcx, "needle", &files, 0, 50, 25, 200, abort, read_context)
                .await;

        assert!(result.is_err(), "aborted batch search must return an error");
        assert!(
            result.unwrap_err().contains("aborted"),
            "error should mention the abort"
        );
    }

    #[tokio::test]
    async fn search_files_with_regex_finds_matches_when_not_aborted() {
        let gcx = make_gcx().await;
        let temp = tempfile::Builder::new()
            .prefix("refact-regex-happy-")
            .tempdir()
            .unwrap();
        let file = temp.path().join("normal.rs");
        fs::write(&file, "alpha\nneedle here\nbeta\n").unwrap();
        let files = vec![file.to_string_lossy().to_string()];

        let abort = Arc::new(AtomicBool::new(false));
        let read_context =
            Arc::new(crate::files_in_workspace::prepare_file_read_context(gcx.clone()).await);
        let outcome =
            search_files_with_regex(gcx, "needle", &files, 1, 50, 25, 200, abort, read_context)
                .await
                .unwrap();

        assert_eq!(outcome.matches.len(), 1);
        assert_eq!(outcome.matches[0].match_line, 2);
        assert!(!outcome.stopped_early);
    }
}
