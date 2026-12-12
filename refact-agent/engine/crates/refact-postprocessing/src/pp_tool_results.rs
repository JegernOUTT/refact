use std::sync::Arc;
use tokenizers::Tokenizer;

use refact_core::chat_types::{ChatContent, ChatMessage, ContextFile, PostprocessSettings};
use crate::config::limits;
use crate::pp_context_files::postprocess_context_files;
use crate::pp_context_provider::PPContextTrait;
use crate::pp_plain_text::apply_output_filter;

const MIN_CONTEXT_SIZE: usize = 8192;

#[derive(Debug)]
pub struct ToolBudget {
    pub tokens_for_code: usize,
    pub tokens_for_text: usize,
}

impl ToolBudget {
    pub fn try_from_n_ctx(n_ctx: usize) -> Result<Self, String> {
        if n_ctx < MIN_CONTEXT_SIZE {
            return Err(format!(
                "Model context size {} is below minimum {} tokens",
                n_ctx, MIN_CONTEXT_SIZE
            ));
        }
        let pp_limits = limits();
        let total = (n_ctx / 2).min(pp_limits.max_tool_budget_tokens);
        Ok(Self {
            tokens_for_code: total,
            tokens_for_text: total * pp_limits.tokens_for_text_percent / 100,
        })
    }
}

pub async fn postprocess_tool_results(
    ctx: Arc<dyn PPContextTrait>,
    tokenizer: Option<Arc<Tokenizer>>,
    mut tool_messages: Vec<ChatMessage>,
    mut context_files: Vec<ContextFile>,
    budget: ToolBudget,
    pp_settings: PostprocessSettings,
    _existing_messages: &[ChatMessage],
) -> Vec<ChatMessage> {
    for message in &mut tool_messages {
        if message.role != "diff"
            && !message.extra.contains_key("edit_result")
            && message
                .extra
                .get("_ui_only")
                .and_then(serde_json::Value::as_bool)
                != Some(true)
        {
            apply_output_filter(message);
        }
    }
    if !context_files.is_empty() {
        let (files, notes) = postprocess_context_files(
            ctx,
            &mut context_files,
            tokenizer,
            budget.tokens_for_code,
            false,
            &pp_settings,
        )
        .await;
        if !notes.is_empty() {
            tool_messages.push(ChatMessage {
                role: "context_file".to_string(),
                content: ChatContent::SimpleText(notes.join("\n")),
                ..Default::default()
            });
        }
        if !files.is_empty() {
            tool_messages.push(ChatMessage {
                role: "context_file".to_string(),
                content: ChatContent::ContextFiles(files),
                ..Default::default()
            });
        }
    }
    tool_messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use crate::config::{install_postprocessing_limits, PostprocessingLimits};

    #[test]
    fn test_tool_budget_from_n_ctx() {
        let _guard = crate::config::test_limits_lock();
        install_postprocessing_limits(PostprocessingLimits::default());

        let budget = ToolBudget::try_from_n_ctx(8192).unwrap();
        assert_eq!(budget.tokens_for_code, 4096);
        assert_eq!(budget.tokens_for_text, 1228);

        let budget_small = ToolBudget::try_from_n_ctx(1000);
        assert!(budget_small.is_err());
        assert!(budget_small.unwrap_err().contains("below minimum"));

        let budget_large = ToolBudget::try_from_n_ctx(128000).unwrap();
        assert_eq!(budget_large.tokens_for_code, 64000);
        assert_eq!(budget_large.tokens_for_text, 19200);
    }

    #[test]
    fn test_tool_budget_respects_installed_ceiling() {
        let _guard = crate::config::test_limits_lock();
        install_postprocessing_limits(PostprocessingLimits::default());
        assert_eq!(
            ToolBudget::try_from_n_ctx(1_000_000)
                .unwrap()
                .tokens_for_code,
            131_072
        );

        install_postprocessing_limits(PostprocessingLimits {
            max_tool_budget_tokens: 262_144,
            ..PostprocessingLimits::default()
        });
        let raised = ToolBudget::try_from_n_ctx(1_000_000).unwrap();

        install_postprocessing_limits(PostprocessingLimits::default());
        assert_eq!(raised.tokens_for_code, 262_144);
        assert_eq!(raised.tokens_for_text, 262_144 * 30 / 100);
    }

    struct StaticPPContext {
        content: String,
    }

    #[async_trait::async_trait]
    impl PPContextTrait for StaticPPContext {
        async fn read_file(&self, path: &PathBuf) -> Result<String, String> {
            if path.ends_with("not_allowed") {
                return Err("access denied".into());
            }
            Ok(self.content.clone())
        }
        async fn correct_to_nearest_filename(&self, path: &str, _limit: usize) -> Vec<String> {
            vec![path.to_string()]
        }
        async fn shortify_paths(&self, paths: &[String]) -> Vec<String> {
            paths.to_vec()
        }
        async fn doc_defs_for_path(
            &self,
            _path: &str,
        ) -> Vec<Arc<refact_core::ast_types::AstDefinition>> {
            vec![]
        }
        fn canonical_path(&self, path: &str) -> PathBuf {
            PathBuf::from(path)
        }
    }

    fn file(name: &str, line1: usize, line2: usize) -> ContextFile {
        ContextFile {
            file_name: name.into(),
            line1,
            line2,
            ..Default::default()
        }
    }

    async fn process(
        text: &str,
        messages: Vec<ChatMessage>,
        files: Vec<ContextFile>,
        history: &[ChatMessage],
    ) -> Vec<ChatMessage> {
        postprocess_tool_results(
            Arc::new(StaticPPContext {
                content: text.into(),
            }),
            None,
            messages,
            files,
            ToolBudget {
                tokens_for_code: 1,
                tokens_for_text: 0,
            },
            PostprocessSettings {
                max_files_n: 1,
                ..Default::default()
            },
            history,
        )
        .await
    }

    #[tokio::test]
    async fn explicit_ranges_preserve_long_lines_repeated_results_and_source_revision() {
        let long = "λ".repeat(12_000);
        let source = format!("before\r\n{long}\r\n\r\nafter");
        let selected = file("file.rs", 2, 3);
        let input = vec![
            selected.clone(),
            ContextFile {
                skip_pp: true,
                ..file("file.rs", 3, 0)
            },
            selected,
        ];
        let first = process(&source, vec![], input.clone(), &[]).await;
        let repeated = process(&source, vec![], input, &first).await;
        assert_eq!(repeated.len(), 1);
        let ChatContent::ContextFiles(files) = &repeated[0].content else {
            panic!("missing source")
        };
        assert_eq!(files.len(), 3);
        let expected = format!("   2 | {long}\r\n   3 | \r\n");
        assert_eq!(files[0].file_content, expected);
        assert_eq!(files[1].file_content, "   3 | \r\n   4 | after");
        assert_eq!(files[2].file_content, expected);
        assert_eq!((files[0].line1, files[0].line2), (2, 3));
        assert_eq!((files[1].line1, files[1].line2), (3, 4));
        let hash = refact_core::chunk_utils::official_text_hashing_function(&source);
        for file in files {
            assert_eq!(file.file_rev.as_ref(), Some(&hash));
        }
    }

    #[tokio::test]
    async fn supplied_content_is_not_reloaded_or_mixed_with_unrequested_lines() {
        let raw = "outside\ntarget\noutside";
        let supplied = format!("  {}\n\n", "xyz".repeat(5000));
        let input = vec![
            ContextFile {
                file_content: raw.into(),
                ..file("requested", 2, 2)
            },
            ContextFile {
                file_content: supplied.clone(),
                skip_pp: true,
                ..file("skill://fixture", 0, 0)
            },
            ContextFile {
                file_content: " \n".into(),
                skip_pp: true,
                ..file("spaces", 0, 0)
            },
        ];
        let result = process("unrelated", vec![], input, &[]).await;
        let ChatContent::ContextFiles(files) = &result[0].content else {
            panic!("missing files")
        };
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].file_content, "   2 | target\n");
        assert_eq!(files[1].file_content, supplied);
        assert_eq!(files[2].file_content, " \n");
    }

    #[tokio::test]
    async fn read_errors_do_not_corrupt_reports_or_expose_unselected_source() {
        let report = r#"{"tool":"chrome","completion":{},"ok":false}"#;
        let msg = ChatMessage {
            role: "tool".into(),
            content: ChatContent::SimpleText(report.into()),
            ..Default::default()
        };
        let result = process(
            "private",
            vec![msg],
            vec![file("not_allowed", 0, 0), file("outside", 9, 12)],
            &[],
        )
        .await;
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].content.content_text_only(), report);
        let notes = result[1].content.content_text_only();
        assert!(notes.contains("access denied"));
        assert!(notes.contains("outside"));
        assert!(!notes.contains("private"));
    }

    #[tokio::test]
    async fn search_and_paired_edit_results_keep_original_order_content_and_metadata() {
        let search = serde_json::json!([
            {"url":"https://example.org/a", "title":"same", "snippet":"first"},
            {"url":"https://example.org/a", "title":"same", "snippet":"second"}
        ]);
        let mut web = ChatMessage {
            role: "tool".into(),
            tool_call_id: "search".into(),
            content: ChatContent::SimpleText("source header\nfirst\nsecond\nfooter".into()),
            ..Default::default()
        };
        web.extra.insert("search_results".into(), search.clone());
        let mut edit = ChatMessage {
            role: "diff".into(),
            tool_call_id: "edit".into(),
            content: ChatContent::SimpleText("raw diff".into()),
            ..Default::default()
        };
        let model = serde_json::json!({"version":1,"model_content":"edit-content".repeat(4000)});
        edit.extra.insert("edit_result".into(), model.clone());
        let mut ui = edit.clone();
        ui.extra.insert("_ui_only".into(), true.into());
        let history = vec![web.clone()];
        let result = process("", vec![web, edit, ui], vec![], &history).await;
        assert_eq!(result.len(), 3);
        assert_eq!(
            result[0].content.content_text_only(),
            "source header\nfirst\nsecond\nfooter"
        );
        assert_eq!(result[0].extra["search_results"], search);
        for msg in &result[1..] {
            assert_eq!(msg.role, "diff");
            assert_eq!(msg.tool_call_id, "edit");
            assert_eq!(msg.content.content_text_only(), "raw diff");
            assert_eq!(msg.extra["edit_result"], model);
        }
        assert!(!result[1].extra.contains_key("_ui_only"));
        assert_eq!(result[2].extra["_ui_only"], true);
    }
}
