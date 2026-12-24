use std::sync::Arc;
use tokio::sync::Mutex as AMutex;
use regex::Regex;
use serde_json::json;
use tokenizers::Tokenizer;
use tracing::{info, warn};

use crate::at_commands::at_commands::{
    AtCommandsContext, AtParam, filter_only_context_file_from_context_tool,
};
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::postprocessing::pp_context_files::postprocess_context_files;
use crate::postprocessing::pp_plain_text::postprocess_plain_text;
use crate::scratchpads::scratchpad_utils::{HasRagResults, max_tokens_for_rag_chat};

pub const MIN_RAG_CONTEXT_LIMIT: usize = 256;

pub async fn run_at_commands_locally(
    ccx: Arc<AMutex<AtCommandsContext>>,
    tokenizer: Option<Arc<Tokenizer>>,
    maxgen: usize,
    mut original_messages: Vec<ChatMessage>,
    stream_back_to_user: &mut HasRagResults,
) -> (Vec<ChatMessage>, bool, bool) {
    let (n_ctx, top_n, is_preview, app, model) = {
        let cgcx = ccx.lock().await;
        (
            cgcx.n_ctx,
            cgcx.top_n,
            cgcx.is_preview,
            cgcx.app.clone(),
            cgcx.current_model.clone(),
        )
    };
    if !is_preview {
        let preview_cache = app.workspace.at_commands_preview_cache.clone();
        preview_cache.lock().await.clear();
    }
    let reserve_for_context = max_tokens_for_rag_chat(n_ctx, maxgen);
    info!("reserve_for_context {} tokens", reserve_for_context);

    let mut any_context_produced = false;
    let mut ran_at_commands = false;

    let mut user_msg_starts = original_messages.len();
    let mut messages_with_at: usize = 0;
    while user_msg_starts > 0 {
        let message = original_messages.get(user_msg_starts - 1).unwrap().clone();
        if message.role == "user" {
            user_msg_starts -= 1;
            if message.content.content_text_only().contains("@") {
                messages_with_at += 1;
            }
        } else {
            break;
        }
    }

    // Token limit works like this:
    // - if there's only 1 user message at the bottom, it receives reserve_for_context tokens for context
    // - if there are N user messages, they receive reserve_for_context/N tokens each (and there's no taking from one to give to the other)
    let messages_after_user_msg = original_messages.split_off(user_msg_starts);
    let mut new_messages = original_messages;
    for (idx, mut msg) in messages_after_user_msg.into_iter().enumerate() {
        let (mut content, original_images) = if let ChatContent::Multimodal(parts) = &msg.content {
            let text = parts
                .iter()
                .filter_map(|p| {
                    if p.m_type == "text" {
                        Some(p.m_content.as_str())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let images = parts
                .iter()
                .filter(|p| p.is_image() || p.is_attachment())
                .cloned()
                .collect::<Vec<_>>();
            (text, Some(images))
        } else {
            (msg.content.content_text_only(), None)
        };
        let content_n_tokens = msg
            .content
            .count_tokens(tokenizer.clone(), &None)
            .unwrap_or(0) as usize;

        let mut context_limit = reserve_for_context / messages_with_at.max(1);
        context_limit = context_limit.saturating_sub(content_n_tokens);

        info!("msg {} user_posted {:?} which is {} tokens, that leaves {} tokens for context of this message", idx + user_msg_starts, crate::nicer_logs::first_n_chars(&content, 50), content_n_tokens, context_limit);

        let written_by_script = msg
            .extra
            .get(refact_chat_api::DELIVERY_EXTRA_KEY)
            .and_then(|stamp| stamp.get("source"))
            .and_then(|source| source.as_str())
            .is_some_and(|source| source.starts_with("engine."));
        let mut messages_exec_output = vec![];
        let mut missing = vec![];
        if content.contains("@") && !written_by_script {
            let (res, members) = execute_at_commands_in_query(ccx.clone(), &mut content).await;
            ran_at_commands |= !members.is_empty();
            missing = failed_commands(&members);
            messages_exec_output.extend(res);
        }

        let mut context_file_pp = filter_only_context_file_from_context_tool(&messages_exec_output);
        // One file that the rules keep from this model must not stop the whole message.
        context_file_pp.retain(|file| {
            let path = std::path::Path::new(&file.file_name);
            let checked = crate::privacy::filename_filter::check_path(&app.gcx, &model, path);
            if let Err(reason) = &checked {
                missing.push(format!("⚠️ `{}`: {reason}", file.file_name));
            }
            checked.is_ok()
        });

        let mut plain_text_messages = vec![];
        for exec_result in messages_exec_output.into_iter() {
            // at commands exec() can produce role "user" "assistant" "diff" "plain_text"
            if let ContextEnum::ChatMessage(raw_msg) = exec_result {
                // means not context_file
                if raw_msg.role != "plain_text" {
                    stream_back_to_user.push_in_json(json!(raw_msg));
                    new_messages.push(raw_msg);
                } else {
                    plain_text_messages.push(raw_msg);
                }
            }
        }

        if !plain_text_messages.is_empty() || !context_file_pp.is_empty() {
            let effective_context_limit = context_limit.max(MIN_RAG_CONTEXT_LIMIT);
            let (tokens_limit_plain, mut tokens_limit_files) = {
                if context_file_pp.is_empty() {
                    (effective_context_limit, 0)
                } else {
                    (effective_context_limit / 2, effective_context_limit / 2)
                }
            };
            info!(
                "context_limit {} tokens_limit_plain {} tokens_limit_files: {}",
                context_limit, tokens_limit_plain, tokens_limit_files
            );

            let t0 = std::time::Instant::now();

            let (pp_plain_text, non_used_plain) = postprocess_plain_text(
                plain_text_messages,
                tokenizer.clone(),
                tokens_limit_plain,
                &None,
            )
            .await;
            for m in pp_plain_text {
                // OUTPUT: plain text after all custom messages
                stream_back_to_user.push_in_json(json!(m));
                new_messages.push(m);
            }
            tokens_limit_files += non_used_plain;
            info!("tokens_limit_files {}", tokens_limit_files);
            let (gcx, mut pp_settings, pp_skeleton) = {
                let cgcx = ccx.lock().await;
                (
                    cgcx.global_context.clone(),
                    cgcx.postprocess_parameters.clone(),
                    cgcx.pp_skeleton,
                )
            };
            pp_settings.use_ast_based_pp = false;
            pp_settings.max_files_n = top_n;
            if pp_skeleton {
                pp_settings.take_floor = 50.0;
            }
            let post_processed = postprocess_context_files(
                gcx.clone(),
                &mut context_file_pp,
                tokenizer.clone(),
                tokens_limit_files,
                false,
                &pp_settings,
            )
            .await;
            let (post_processed_files, notes) = post_processed;
            missing.extend(notes);
            if !post_processed_files.is_empty() {
                any_context_produced = true;
                let message = ChatMessage {
                    role: "context_file".to_string(),
                    content: ChatContent::ContextFiles(post_processed_files),
                    ..Default::default()
                };
                stream_back_to_user.push_in_json(json!(message));
                new_messages.push(message);
            }
            info!(
                "postprocess_plain_text_messages + postprocess_context_files {:.3}s",
                t0.elapsed().as_secs_f32()
            );
        }

        if !missing.is_empty() {
            let message = shortfall(missing);
            stream_back_to_user.push_in_json(json!(message));
            new_messages.push(message);
        }

        if content.trim().len() > 0 || original_images.is_some() {
            msg.content = if let Some(mut images) = original_images {
                let mut parts = vec![];
                if !content.trim().is_empty() {
                    parts.push(crate::scratchpads::multimodality::MultimodalElement {
                        m_type: "text".to_string(),
                        m_content: content,
                    });
                }
                parts.append(&mut images);
                ChatContent::Multimodal(parts)
            } else {
                ChatContent::SimpleText(content)
            };
            stream_back_to_user.push_in_json(json!(msg));
            new_messages.push(msg);
        }
    }

    (new_messages, any_context_produced, ran_at_commands)
}

/// A line for each command that did not run. `members` has every command before its arguments.
fn failed_commands(members: &[AtCommandMember]) -> Vec<String> {
    let mut lines = vec![];
    for (index, command) in members.iter().enumerate() {
        if command.kind != "cmd" || command.ok {
            continue;
        }
        let argument = members.get(index + 1).filter(|next| next.kind == "arg");
        let argument = argument.map_or(String::new(), |argument| format!(" {}", argument.text));
        let reason = command.reason.as_deref().unwrap_or("it failed");
        lines.push(format!("⚠️ `{}{argument}`: {reason}", command.text));
    }
    lines
}

/// Tells the model what the commands of a message did not bring. A client can show it to the user
/// like an error, under this title.
fn shortfall(lines: Vec<String>) -> ChatMessage {
    let mut message = ChatMessage::new("plain_text".to_string(), lines.join("\n"));
    let title = "Not everything in the message could be attached";
    message
        .extra
        .insert("error_info".to_string(), json!({"title": title}));
    message
}

pub async fn correct_at_arg(
    ccx: Arc<AMutex<AtCommandsContext>>,
    param: &Box<dyn AtParam>,
    arg: &mut AtCommandMember,
) {
    if param.is_value_valid(ccx.clone(), &arg.text).await {
        return;
    }
    let completion = match param.param_completion(ccx.clone(), &arg.text).await.get(0) {
        Some(x) => x.clone(),
        None => {
            arg.ok = false;
            arg.reason = Some("incorrect argument; failed to complete".to_string());
            return;
        }
    };
    if !param.is_value_valid(ccx.clone(), &completion).await {
        arg.ok = false;
        arg.reason = Some("incorrect argument; completion did not help".to_string());
        return;
    }
    arg.text = completion;
}

pub async fn execute_at_commands_in_query(
    ccx: Arc<AMutex<AtCommandsContext>>,
    query: &mut String,
) -> (Vec<ContextEnum>, Vec<AtCommandMember>) {
    let at_commands = ccx.lock().await.at_commands.clone();
    let at_command_names = at_commands.keys().map(|x| x.clone()).collect::<Vec<_>>();
    let mut context_enums = vec![];
    let mut highlight_members = vec![];
    let mut clips: Vec<(String, usize, usize)> = vec![];

    let words = parse_words_from_line(query);
    for (w_idx, (word, pos1, pos2)) in words.iter().enumerate() {
        let cmd = match at_commands.get(word) {
            Some(c) => c,
            None => {
                continue;
            }
        };
        let args = words
            .iter()
            .skip(w_idx + 1)
            .map(|x| x.clone())
            .collect::<Vec<_>>();

        let mut cmd_member = AtCommandMember::new("cmd".to_string(), word.clone(), *pos1, *pos2);
        let mut arg_members = vec![];
        for (text, pos1, pos2) in args.iter().map(|x| x.clone()) {
            if at_command_names.contains(&text) {
                break;
            }
            // TODO: break if there's \n\n
            arg_members.push(AtCommandMember::new(
                "arg".to_string(),
                path_of_address(text),
                pos1,
                pos2,
            ));
        }

        match cmd
            .at_execute(ccx.clone(), &mut cmd_member, &mut arg_members)
            .await
        {
            Ok((res, text_on_clip)) => {
                context_enums.extend(res);
                clips.push((
                    text_on_clip,
                    cmd_member.pos1,
                    arg_members
                        .last()
                        .map(|x| x.pos2)
                        .unwrap_or(cmd_member.pos2),
                ));
            }
            Err(e) => {
                warn!("can't execute command that indicated it can execute: {}", e);
                cmd_member.ok = false;
                cmd_member.reason = Some(e);
            }
        }
        highlight_members.push(cmd_member);
        highlight_members.extend(arg_members);
    }
    for (text_on_clip, pos1, pos2) in clips.iter().rev() {
        // info!("replacing {:?}..{:?} with {:?}", *pos1, *pos2, text_on_clip);
        query.replace_range(*pos1..*pos2, text_on_clip);
    }
    // info!("query after at-commands: \n{:?}\n", query);
    (context_enums, highlight_members)
}

/// Editors give the `file:` address of a path that is not one word, such as one with spaces.
fn path_of_address(word: String) -> String {
    let address = url::Url::parse(&word).ok();
    let address = address.filter(|address| address.scheme() == "file");
    let path = address.and_then(|address| address.to_file_path().ok());
    path.map_or(word, |path| path.to_string_lossy().into_owned())
}

/// The arguments of a slash command: `@file` and `@tree` are one with the path that follows.
pub fn arguments_with_paths(words: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut arguments: Vec<String> = Vec::new();
    for word in words {
        match arguments.last_mut() {
            Some(command) if matches!(command.as_str(), "@file" | "@tree") => {
                command.push(' ');
                command.push_str(&word);
            }
            _ => arguments.push(word),
        }
    }
    arguments
}

#[derive(Debug, Clone, Default)]
pub struct AtCommandMember {
    pub kind: String,
    pub text: String,
    pub pos1: usize,
    pub pos2: usize,
    pub ok: bool,
    pub reason: Option<String>,
}

impl AtCommandMember {
    pub fn new(kind: String, text: String, pos1: usize, pos2: usize) -> Self {
        Self {
            kind,
            text,
            pos1,
            pos2,
            ok: true,
            reason: None,
        }
    }
}

pub fn parse_words_from_line(line: &String) -> Vec<(String, usize, usize)> {
    fn trim_punctuation(s: &str) -> &str {
        s.trim_end_matches(&['!', '.', ',', '?'][..])
    }

    let word_regex = Regex::new(r"@?\S+").expect("Invalid regex");

    let mut results = vec![];
    for m in word_regex.find_iter(line) {
        let trimmed = trim_punctuation(m.as_str());
        if !trimmed.is_empty() {
            results.push((trimmed.to_string(), m.start(), m.start() + trimmed.len()));
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::at_commands::at_commands::{AtCommand, AtParam};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Probe {
        params: Vec<Box<dyn AtParam>>,
        runs: Arc<AtomicUsize>,
        finds: Vec<ContextEnum>,
    }

    #[async_trait::async_trait]
    impl AtCommand for Probe {
        fn params(&self) -> &Vec<Box<dyn AtParam>> {
            &self.params
        }
        async fn at_execute(
            &self,
            _ccx: Arc<AMutex<AtCommandsContext>>,
            _cmd: &mut AtCommandMember,
            _args: &mut Vec<AtCommandMember>,
        ) -> Result<(Vec<ContextEnum>, String), String> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok((self.finds.clone(), "expanded".to_string()))
        }
    }

    /// What is left of a message in a project at `root`, and what comes with it.
    async fn expanded(root: &std::path::Path, message: String) -> (String, Vec<ContextEnum>) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
        let ccx = AtCommandsContext::new(
            gcx,
            8192,
            1,
            false,
            vec![],
            "at-paths".into(),
            None,
            String::new(),
            None,
            None,
        )
        .await;
        let mut text = message;
        let ccx = Arc::new(AMutex::new(ccx));
        let (found, _) = execute_at_commands_in_query(ccx, &mut text).await;
        (text, found)
    }

    #[tokio::test]
    async fn a_command_takes_its_path_and_leaves_the_rest_of_the_message() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join("my docs");
        let file = folder.join("read me.md");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join("plain.md"), "plain\n").unwrap();
        let address = |path: &std::path::Path| url::Url::from_file_path(path).unwrap();

        let message = format!("See @file {}:2-3, and go on", address(&file));
        let (text, found) = expanded(&root, message).await;
        assert_eq!(text, format!("See {}:2-3, and go on", file.display()));
        let [ContextEnum::ContextFile(found)] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert_eq!(found.file_name, file.to_string_lossy());
        assert_eq!((found.line1, found.line2), (2, 3));

        for folder in [address(&folder).to_string(), root.display().to_string()] {
            let (text, found) = expanded(&root, format!("Look at @tree {folder} and go on")).await;
            assert_eq!(text, "Look at  and go on", "{folder}");
            assert_eq!(found.len(), 1, "{folder}");
        }
    }

    #[tokio::test]
    async fn the_files_of_every_command_keep_to_the_rules_and_what_is_missing_is_told() {
        let temp = crate::test_paths::tempdir();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let zone = refact_privacy::Zone {
            name: "secrets".into(),
            patterns: vec!["*.env".into()],
            send_to: vec!["another provider".into()],
        };
        let policy = refact_privacy::PrivacyPolicy {
            zones: vec![zone],
            ..Default::default()
        };
        crate::privacy::save_privacy_policy(gcx.clone(), policy)
            .await
            .unwrap();
        let mut ccx = AtCommandsContext::new(
            gcx,
            8192,
            1,
            false,
            vec![],
            "at-files".into(),
            None,
            "model".into(),
            None,
            None,
        )
        .await;
        let found = |name: &str, text: &str| {
            let path = temp.path().join(name);
            let file = json!({"file_name": path, "file_content": text, "line1": 1, "line2": 1});
            ContextEnum::ContextFile(serde_json::from_value(file).unwrap())
        };
        let probe = Probe {
            params: Vec::new(),
            runs: Default::default(),
            finds: vec![
                found("open.rs", "open"),
                found("keys.env", "TOKEN=abc"),
                found("gone.rs", ""),
            ],
        };
        ccx.at_commands.insert("@probe".into(), Arc::new(probe));
        let (rows, produced, _) = run_at_commands_locally(
            Arc::new(AMutex::new(ccx)),
            None,
            1024,
            vec![ChatMessage::new("user".into(), "@probe".into())],
            &mut HasRagResults::new(),
        )
        .await;
        assert!(produced);
        let [files, told, _user] = rows.as_slice() else {
            panic!("{rows:?}")
        };
        let ChatContent::ContextFiles(files) = &files.content else {
            panic!("{files:?}")
        };
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].file_name.ends_with("open.rs"));
        let told = told.content.content_text_only();
        let lines: Vec<_> = told.lines().collect();
        assert_eq!(lines.len(), 2, "{told}");
        assert!(lines[0].contains("keys.env"), "{told}");
        assert!(lines[0].contains("privacy rules do not allow"), "{told}");
        assert!(lines[1].contains("gone.rs"), "{told}");
        assert!(!format!("{rows:?}").contains("TOKEN=abc"));
    }

    #[tokio::test]
    async fn at_commands_run_for_typed_text_and_never_for_text_a_script_wrote() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut ccx = AtCommandsContext::new(
            gcx,
            8192,
            1,
            false,
            vec![],
            "at-literal".into(),
            None,
            String::new(),
            None,
            None,
        )
        .await;
        let runs = Arc::new(AtomicUsize::new(0));
        ccx.at_commands.insert(
            "@probe".into(),
            Arc::new(Probe {
                params: Vec::new(),
                runs: runs.clone(),
                finds: Vec::new(),
            }),
        );
        let ccx = Arc::new(AMutex::new(ccx));
        let text = "look @probe here";
        let user = || ChatMessage::new("user".into(), text.into());
        let last_text =
            |messages: &[ChatMessage]| messages.last().unwrap().content.content_text_only();
        let (out, produced, ran_at_commands) = run_at_commands_locally(
            ccx.clone(),
            None,
            1024,
            vec![user()],
            &mut HasRagResults::new(),
        )
        .await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(last_text(&out), "look expanded");
        assert!(!produced);
        assert!(ran_at_commands);
        for source in [
            "engine.chats.patch",
            "engine.chats.send",
            "engine.chat.send",
            "engine.chats.create",
            "engine.chats.edit_message",
            "engine.chats.retry_from",
        ] {
            let delivery = refact_chat_api::PendingDelivery::new(
                vec![user()],
                refact_chat_api::PushMode::WhenIdle,
                source,
                true,
            );
            let (out, _, _) = run_at_commands_locally(
                ccx.clone(),
                None,
                1024,
                delivery.stamp_messages(),
                &mut HasRagResults::new(),
            )
            .await;
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{source}");
            assert_eq!(last_text(&out), text, "{source}");
        }
        let delivery = refact_chat_api::PendingDelivery::new(
            vec![user()],
            refact_chat_api::PushMode::WhenIdle,
            "scheduler.cron",
            true,
        );
        run_at_commands_locally(
            ccx.clone(),
            None,
            1024,
            delivery.stamp_messages(),
            &mut HasRagResults::new(),
        )
        .await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            2,
            "other deliveries keep running at commands"
        );
    }
}
