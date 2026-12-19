#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct RmOutput {
    pub removed: Vec<String>,
    pub dry_run: bool,
}

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use serde_json::{Map, Value};
use tokio::fs;
use async_trait::async_trait;
use tokio::sync::Mutex as AMutex;
use serde_json::json;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::at_commands::at_file::return_one_candidate_or_a_good_error;
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum, DiffChunk};
use crate::files_correction::{
    canonical_path, correct_to_nearest_dir_path, correct_to_nearest_filename,
    get_unscoped_project_dirs, preprocess_path_for_normalization,
};
use crate::files_in_workspace::{
    get_file_text_from_memory_or_disk, remove_memory_document_for_path,
    remove_memory_documents_under_path,
};
use crate::privacy::{check_file_privacy, load_privacy_if_needed, FilePrivacyLevel};
use crate::tools::file_edit::auxiliary::{check_scope_guard, resolve_path_with_scope};
use crate::tools::tools_description::{
    MatchConfirmDeny, MatchConfirmDenyResult, Tool, ToolDesc, ToolSource, ToolSourceType,
    json_schema_from_params,
};
use crate::wiring::integrations::integr_abstract::IntegrationConfirmation;

pub struct ToolRm {
    pub config_path: String,
}

impl ToolRm {
    fn preformat_path(path: &String) -> String {
        let trimmed = path.trim_end_matches(&['/', '\\'][..]);
        if trimmed.is_empty() {
            path.clone()
        } else {
            trimmed.to_string()
        }
    }

    fn parse_recursive(args: &HashMap<String, Value>) -> Result<(bool, bool), String> {
        let recursive = match args.get("recursive") {
            Some(Value::Null) | None => false,
            Some(value) => match refact_tool_api::coerce_bool(value) {
                Some(value) => value,
                None if value.is_string() => false,
                None => return Err(format!("Expected boolean for 'recursive', got {:?}", value)),
            },
        };
        let dry_run = args
            .get("dry_run")
            .and_then(refact_tool_api::coerce_bool)
            .unwrap_or(false);
        Ok((recursive, dry_run))
    }
}

#[async_trait]
impl Tool for ToolRm {
    async fn command_to_match_against_confirm_deny(
        &self,
        _ccx: Arc<AMutex<AtCommandsContext>>,
        args: &HashMap<String, Value>,
    ) -> Result<String, String> {
        let path = match args.get("path") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            _ => return Ok("".to_string()),
        };
        let (recursive, dry_run) = Self::parse_recursive(args).unwrap_or((false, false));
        Ok(format!(
            "rm {} {} {}",
            if recursive { "-r" } else { "" },
            if dry_run { "--dry-run" } else { "" },
            path
        ))
    }

    fn confirm_deny_rules(&self) -> Option<IntegrationConfirmation> {
        Some(IntegrationConfirmation {
            ask_user: vec!["*".to_string()],
            deny: vec![],
        })
    }

    async fn match_against_confirm_deny(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        args: &HashMap<String, Value>,
    ) -> Result<MatchConfirmDeny, String> {
        let command_to_match = self
            .command_to_match_against_confirm_deny(ccx.clone(), &args)
            .await
            .map_err(|e| format!("Error getting tool command to match: {}", e))?;
        Ok(MatchConfirmDeny {
            result: MatchConfirmDenyResult::CONFIRMATION,
            command: command_to_match,
            rule: "default".to_string(),
        })
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        // Get "path" argument.
        let path_str = match args.get("path") {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                Self::preformat_path(&s.trim().to_string())
            }
            _ => return Err("Missing required argument `path`".to_string()),
        };
        let path_str = preprocess_path_for_normalization(path_str);

        let has_wildcard = path_str.contains('*') || path_str.contains('[') || {
            let mut only_slashes_before = true;
            for c in path_str.chars() {
                if c == '?' && !only_slashes_before {
                    break;
                }
                if c != '/' && c != '\\' {
                    only_slashes_before = false;
                }
            }
            path_str.chars().any(|c| c == '?') && !only_slashes_before
        };
        if has_wildcard {
            return Err(
                "⚠️ Wildcards not supported. 💡 Use exact path (use tree() to find files)"
                    .to_string(),
            );
        }

        let (recursive, dry_run) = Self::parse_recursive(args)?;
        let (gcx, execution_scope, top_n) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.app.gcx.clone(),
                cgcx.execution_scope.clone(),
                cgcx.top_n,
            )
        };

        let privacy_settings = load_privacy_if_needed(gcx.clone()).await;
        let scoped_path = resolve_path_with_scope(
            Path::new(&path_str),
            privacy_settings.clone(),
            execution_scope.as_ref(),
            true,
        )
        .transpose()?;

        let (true_path, corrected_path, scope_warnings, corrections) =
            if let Some(resolved) = scoped_path {
                let corrected_path = resolved.path.to_string_lossy().to_string();
                let corrections = path_str != corrected_path || !resolved.warnings.is_empty();
                (
                    resolved.path,
                    corrected_path,
                    resolved.warnings,
                    corrections,
                )
            } else {
                let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;

                let file_candidates =
                    correct_to_nearest_filename(gcx.clone(), &path_str, false, top_n).await;
                let dir_candidates =
                    correct_to_nearest_dir_path(gcx.clone(), &path_str, false, top_n).await;
                let corrected_path = if !file_candidates.is_empty() {
                    return_one_candidate_or_a_good_error(
                        gcx.clone(),
                        &path_str,
                        &file_candidates,
                        &project_dirs,
                        false,
                    )
                    .await?
                } else if !dir_candidates.is_empty() {
                    return_one_candidate_or_a_good_error(
                        gcx.clone(),
                        &path_str,
                        &dir_candidates,
                        &project_dirs,
                        true,
                    )
                    .await?
                } else {
                    return Err(format!(
                        "⚠️ Path '{}' not found. 💡 Use tree() to explore or check spelling",
                        path_str
                    ));
                };

                let true_path = canonical_path(&corrected_path);

                if let Err(e) = check_file_privacy(
                    privacy_settings.clone(),
                    &true_path,
                    &FilePrivacyLevel::AllowToSendAnywhere,
                ) {
                    return Err(format!("Cannot rm '{}': {}", path_str, e));
                }

                let is_within_project = project_dirs.iter().any(|p| true_path.starts_with(p));
                let (app, chat_id) = {
                    let context = ccx.lock().await;
                    (context.app.clone(), context.chat_id.clone())
                };
                if !is_within_project
                    && !gcx.cmdline.inside_container
                    && !Box::pin(crate::python_tool::workspace::is_own_artifact_path(
                        &app, &chat_id, &true_path,
                    ))
                    .await
                {
                    return Err(format!(
                    "⚠️ '{}' is outside project directories. 💡 rm() only works within workspace",
                    path_str
                ));
                }

                let corrections = path_str != corrected_path;
                (true_path, corrected_path, Vec::new(), corrections)
            };

        crate::tools::file_edit::auxiliary::refuse_protected_path_repair(
            &gcx,
            execution_scope.as_ref(),
            &path_str,
            &true_path,
        )?;
        check_scope_guard(&ccx, &true_path).await?;

        // Check if path exists.
        if !true_path.exists() {
            return Err(format!("Path '{}' does not exist", corrected_path));
        }

        // Check if we have write permission to the parent directory.
        if let Some(parent) = true_path.parent() {
            let parent_metadata = fs::metadata(parent)
                .await
                .map_err(|e| format!("Failed to check parent directory permissions: {}", e))?;
            if parent_metadata.permissions().readonly() {
                return Err(format!(
                    "No write permission to parent directory of '{}'",
                    corrected_path
                ));
            }
        }

        let mut file_content = String::new();
        let mut file_size = None;
        let is_dir = true_path.is_dir();
        if !is_dir {
            file_content = match get_file_text_from_memory_or_disk(gcx.clone(), &true_path).await {
                Ok(content) => content,
                Err(e) => {
                    tracing::warn!("Failed to get file content: {}", e);
                    String::new()
                }
            };
            if let Ok(meta) = fs::metadata(&true_path).await {
                file_size = Some(meta.len());
            }
        }
        let mut messages: Vec<ContextEnum> = Vec::new();
        let mut write_notices = Vec::new();
        if !scope_warnings.is_empty() {
            messages.push(ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(scope_warnings.join("\n")),
                tool_calls: None,
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            }));
        }
        if is_dir {
            if !recursive {
                return Err(format!(
                    "⚠️ '{}' is a directory. 💡 Use rm(path:'{}', recursive:true)",
                    corrected_path, corrected_path
                ));
            }
            if dry_run {
                messages.push(ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(format!(
                        "[Dry run] Would remove directory '{}'",
                        corrected_path
                    )),
                    tool_calls: None,
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                }));
                crate::tools::file_edit::output::attach(
                    &mut messages,
                    &RmOutput {
                        removed: vec![],
                        dry_run,
                    },
                );
                return Ok((corrections, messages));
            }
            // The tool runner's actor (a collaboration participant keeps one
            // across turns); a direct call is attributed to its chat.
            let actor = match crate::file_activity::current_actor() {
                Some(actor) => actor,
                None => ccx.lock().await.chat_id.clone(),
            };
            let (removed, notices) = crate::file_activity::collect_write_notices(async {
                let guard = crate::file_activity::begin_write(
                    Some(&actor),
                    &true_path,
                    crate::file_activity::WriteIntent::Tree,
                    "rm",
                )
                .await?;
                fs::remove_dir_all(&true_path).await.map_err(|e| {
                    format!("Failed to remove directory '{}': {}", corrected_path, e)
                })?;
                guard.commit(crate::file_activity::WriteKind::Deleted, None);
                Ok::<(), String>(())
            })
            .await;
            removed?;
            write_notices.extend(notices);
            remove_memory_documents_under_path(gcx.clone(), &true_path).await;
            messages.push(ContextEnum::ChatMessage(ChatMessage {
                role: "tool".to_string(),
                content: ChatContent::SimpleText(format!("Removed directory '{}'", corrected_path)),
                tool_calls: None,
                tool_call_id: tool_call_id.clone(),
                ..Default::default()
            }));
        } else {
            if dry_run {
                messages.push(ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(format!(
                        "[Dry run] Would remove file '{}'",
                        corrected_path
                    )),
                    tool_calls: None,
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                }));
                crate::tools::file_edit::output::attach(
                    &mut messages,
                    &RmOutput {
                        removed: vec![],
                        dry_run,
                    },
                );
                return Ok((corrections, messages));
            }
            // The tool runner's actor (a collaboration participant keeps one
            // across turns); a direct call is attributed to its chat.
            let actor = match crate::file_activity::current_actor() {
                Some(actor) => actor,
                None => ccx.lock().await.chat_id.clone(),
            };
            crate::tools::file_edit::auxiliary::refuse_unsaved_editor_buffer(
                gcx.clone(),
                Some(actor.as_str()),
                &true_path,
            )
            .await?;
            let (removed, notices) = crate::file_activity::collect_write_notices(async {
                let guard = crate::file_activity::begin_write(
                    Some(&actor),
                    &true_path,
                    crate::file_activity::WriteIntent::Delete,
                    "rm",
                )
                .await?;
                if let Ok(disk) = fs::read_to_string(&true_path).await {
                    if disk != file_content {
                        return Err("delete preimage changed or buffer differs from disk; reread before retrying".to_string());
                    }
                }
                fs::remove_file(&true_path)
                    .await
                    .map_err(|e| format!("Failed to remove file '{}': {}", corrected_path, e))?;
                remove_memory_document_for_path(gcx.clone(), &true_path).await;
                guard.commit(crate::file_activity::WriteKind::Deleted, None);
                Ok::<(), String>(())
            })
            .await;
            removed?;
            write_notices.extend(notices);
            if !file_content.is_empty() {
                let diff_chunk = DiffChunk {
                    file_name: corrected_path.clone(),
                    file_action: "remove".to_string(),
                    line1: 1,
                    line2: file_content.lines().count(),
                    lines_remove: file_content.clone(),
                    lines_add: "".to_string(),
                    lines_before: None,
                    lines_after: None,
                    file_name_rename: None,
                    is_file: true,
                    application_details: format!("File `{}` removed", corrected_path),
                };
                messages.push(ContextEnum::ChatMessage(ChatMessage {
                    role: "diff".to_string(),
                    content: ChatContent::SimpleText(json!([diff_chunk]).to_string()),
                    tool_calls: None,
                    tool_call_id: tool_call_id.clone(),
                    extra: Map::from_iter([(
                        "diff_state".to_string(),
                        Value::String("applied".to_string()),
                    )]),
                    ..Default::default()
                }));
            } else {
                let mut message = format!("Removed file '{}'", corrected_path);
                if let Some(file_size) = file_size {
                    message = format!(
                        "{} ({})",
                        message,
                        crate::nicer_logs::human_readable_bytes(file_size)
                    );
                }
                messages.push(ContextEnum::ChatMessage(ChatMessage {
                    role: "tool".to_string(),
                    content: ChatContent::SimpleText(message),
                    tool_calls: None,
                    tool_call_id: tool_call_id.clone(),
                    ..Default::default()
                }));
            }
        }

        let content = crate::tools::file_edit::edit_output::edit_model_content(
            &corrected_path,
            "delete",
            if is_dir || (file_content.is_empty() && file_size != Some(0)) {
                None
            } else {
                Some(file_content.as_str())
            },
            None,
            &[],
        );
        crate::tools::file_edit::edit_output::push_write_notices(
            &mut messages,
            tool_call_id,
            write_notices,
        );
        crate::tools::file_edit::edit_output::finish_edit_output(&mut messages, content);
        crate::tools::file_edit::output::attach(
            &mut messages,
            &RmOutput {
                removed: vec![corrected_path],
                dry_run,
            },
        );
        Ok((corrections, messages))
    }

    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "rm".to_string(),
            display_name: "rm".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: false,
            description: "Deletes a file or directory. Use recursive=true for directories. Set dry_run=true to preview without deletion.".to_string(),
            input_schema: json_schema_from_params(&[("path", "string", "Absolute or relative path of the file or directory to delete."), ("recursive", "boolean", "If true and target is a directory, delete recursively. Defaults to false."), ("dry_run", "boolean", "If true, only report what would be done without deleting.")], &["path"]),
            output_schema: Some(refact_tool_api::tool_output::output_schema_for::<RmOutput>()),
            annotations: None,
        }
    }
}
