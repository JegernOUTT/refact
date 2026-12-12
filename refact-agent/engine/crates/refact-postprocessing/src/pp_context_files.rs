use std::sync::Arc;
use tracing::{info, warn};
use tokenizers::Tokenizer;
use indexmap::IndexMap;
use refact_core::ast_types::SymbolType;

use refact_core::chat_types::{ContextFile, PostprocessSettings};
use refact_core::ast_types::AstDefinition;
use refact_core::custom_error::last_n_chars;
use refact_core::chunk_utils::official_text_hashing_function;
use crate::pp_context_provider::PPContextTrait;
use crate::pp_utils::{
    color_with_gradient_type, colorize_comments_up, colorize_if_more_useful, colorize_minus_one,
    colorize_parentof, downgrade_lines_if_subsymbol,
};

pub const RESERVE_FOR_QUESTION_AND_FOLLOWUP: usize = 1024;
pub const DEBUG: usize = 0;

#[derive(Debug)]
pub struct PPFile {
    pub symbols_sorted_by_path_len: Vec<Arc<AstDefinition>>,
    pub file_content: String,
    pub file_rev: Option<String>,
    pub cpath: String,
    pub cpath_symmetry_breaker: f32,
    pub shorter_path: String,
}

#[derive(Debug, Clone)]
pub struct FileLine {
    pub file_ref: Arc<PPFile>,
    pub line_n: usize,
    pub line_content: String,
    pub useful: f32,
    pub color: String,
    pub take: bool,
    pub take_ignoring_floor: bool,
}

fn collect_lines_from_files(
    files: Vec<Arc<PPFile>>,
    settings: &PostprocessSettings,
) -> IndexMap<String, Vec<FileLine>> {
    let mut lines_in_files = IndexMap::new();
    for file_ref in files {
        for (line_n, line) in file_ref.file_content.lines().enumerate() {
            let a = FileLine {
                file_ref: file_ref.clone(),
                line_n,
                line_content: line.to_owned(),
                useful: 0.0,
                color: "".to_string(),
                take: false,
                take_ignoring_floor: false,
            };
            let lines_in_files_mut = lines_in_files
                .entry(file_ref.cpath.clone())
                .or_insert(vec![]);
            lines_in_files_mut.push(a);
        }
    }
    for lines in lines_in_files.values_mut().filter(|x| !x.is_empty()) {
        let file = lines.first().unwrap().file_ref.clone();
        if DEBUG >= 2 {
            info!(
                "file_ref {:?} has {} bytes, {} symbols",
                file.cpath,
                file.file_content.len(),
                file.symbols_sorted_by_path_len.len()
            );
        }
        for s in file.symbols_sorted_by_path_len.iter() {
            if DEBUG >= 2 {
                info!(
                    "    {} {:?} {}-{}",
                    s.path(),
                    s.symbol_type,
                    s.full_line1(),
                    s.full_line2()
                );
            }
            if s.symbol_type == SymbolType::CommentDefinition {
                let useful = settings.useful_symbol_default;
                colorize_if_more_useful(
                    lines,
                    s.full_line1().saturating_sub(1),
                    s.full_line2(),
                    "comment".to_string(),
                    useful,
                );
            } else {
                let mut useful = settings.useful_symbol_default;
                if s.symbol_type == SymbolType::StructDeclaration {
                    useful = 65.0;
                }
                if s.symbol_type == SymbolType::FunctionDeclaration {
                    useful = 55.0;
                }
                colorize_if_more_useful(
                    lines,
                    s.full_line1().saturating_sub(1),
                    s.full_line2(),
                    format!("{}", s.path()),
                    useful,
                );
            }
        }
        colorize_if_more_useful(
            lines,
            0,
            lines.len(),
            "empty".to_string(),
            settings.useful_background,
        );
    }

    for (file_name, lines) in lines_in_files.iter_mut() {
        let file = lines.first().unwrap().file_ref.clone();
        if file.symbols_sorted_by_path_len.is_empty() {
            info!("{file_name} ignoring skeletonize because no symbols found in the file, maybe the file format is not supported or the file is empty");
        }
    }

    lines_in_files
}

async fn convert_input_into_usefullness(
    context_file_vec: &Vec<ContextFile>,
    lines_in_files: &mut IndexMap<String, Vec<FileLine>>,
    settings: &PostprocessSettings,
) {
    for msg in context_file_vec.iter() {
        let lines = match lines_in_files.get_mut(&msg.file_name) {
            Some(x) => x,
            None => {
                warn!(
                    "file not found by name {:?} or cpath {:?}",
                    msg.file_name, msg.file_name
                );
                continue;
            }
        };
        if lines.is_empty() {
            continue;
        }
        if msg.usefulness.is_sign_negative() {
            colorize_minus_one(
                lines,
                msg.line1.saturating_sub(1),
                msg.line2.min(lines.len()),
            );
            continue;
        }

        if msg.line1 > lines.len() || msg.line2 > lines.len() {
            warn!("Input ContextFile line numbers ({}, {}) exceed file length {} for {:?}, gradient coloring may be affected",
                msg.line1, msg.line2, lines.len(), msg.file_name);
        }

        color_with_gradient_type(msg, lines);

        let file_ref = lines.first().unwrap().file_ref.clone();
        let file_nice_path = last_n_chars(&file_ref.cpath, 30);

        let mut symdefs = vec![];
        if !msg.symbols.is_empty() {
            for looking_for in msg.symbols.iter() {
                let colon_colon_looking_for = format!("::{}", looking_for.trim());
                for x in file_ref.symbols_sorted_by_path_len.iter() {
                    if x.path().ends_with(colon_colon_looking_for.as_str()) {
                        symdefs.push(x);
                        break;
                    }
                }
            }
        }

        if !symdefs.is_empty() {
            for s in symdefs {
                info!(
                    "+ symbol {} at {}:{}-{} usefulness={:.2}",
                    s.path_drop0(),
                    file_nice_path,
                    msg.line1,
                    msg.line2,
                    msg.usefulness
                );
                if DEBUG >= 1 {
                    info!(
                        "+ search result {} {:?} {:.2}",
                        s.path(),
                        s.symbol_type,
                        msg.usefulness
                    );
                }
                colorize_if_more_useful(
                    lines,
                    s.full_line1().saturating_sub(1),
                    s.full_line2(),
                    format!("{}", s.path()),
                    msg.usefulness,
                );
                let mut parent_path = s.official_path.clone();
                if parent_path.len() > 1 {
                    parent_path.pop();
                    let parent_path_str = parent_path.join("::");
                    colorize_parentof(
                        lines,
                        &parent_path_str,
                        settings.useful_symbol_default,
                        msg.usefulness * settings.downgrade_parent_coef,
                    );
                }
            }
        } else if msg.line1 == 0 && msg.line2 == 0 && msg.symbols.is_empty() {
            info!(
                "+ file mention without specifics, {}:{}-{} usefulness={:.2}",
                file_nice_path, msg.line1, msg.line2, msg.usefulness
            );
            colorize_if_more_useful(lines, 0, lines.len(), "nosymb".to_string(), msg.usefulness);
        } else if msg.line1 == 0 && msg.line2 == 0 && !msg.symbols.is_empty() {
            info!(
                "- symbols {:?} not found in {}:{}-{} usefulness={:.2}",
                msg.symbols, file_nice_path, msg.line1, msg.line2, msg.usefulness
            );
            colorize_if_more_useful(lines, 0, lines.len(), "nosymb".to_string(), msg.usefulness);
        } else {
            info!(
                "+ search result without symbol, {}:{}-{} usefulness={:.2}",
                file_nice_path, msg.line1, msg.line2, msg.usefulness
            );
            if msg.line1 == 0
                || msg.line2 == 0
                || msg.line1 > msg.line2
                || msg.line1 > lines.len()
                || msg.line2 > lines.len()
            {
                warn!("range in search results is outside of file lines that actually exist {}:{}-{}; actual len: {}", file_nice_path, msg.line1, msg.line2, lines.len());
            }
            colorize_if_more_useful(
                lines,
                msg.line1.saturating_sub(1),
                msg.line2,
                "nosymb".to_string(),
                msg.usefulness,
            );
        }

        colorize_comments_up(lines, settings);
    }
}

fn downgrade_sub_symbols(
    lines_in_files: &mut IndexMap<String, Vec<FileLine>>,
    settings: &PostprocessSettings,
) {
    for lines in lines_in_files.values_mut().filter(|x| !x.is_empty()) {
        let file_ref = lines.first().unwrap().file_ref.clone();
        if DEBUG >= 2 {
            info!("downgrading body of symbols in {:?}", file_ref.cpath);
        }
        for s in file_ref.symbols_sorted_by_path_len.iter() {
            if DEBUG >= 2 {
                info!(
                    "    {} {:?} {}-{}",
                    s.path(),
                    s.symbol_type,
                    s.full_line1(),
                    s.full_line2()
                );
            }
            if s.body_line1 > 0 && s.body_line1 >= s.body_line2 {
                downgrade_lines_if_subsymbol(
                    lines,
                    s.body_line1 - 1,
                    s.body_line1,
                    &format!("{}::body", s.path()),
                    settings.downgrade_body_coef,
                );
            }
        }
    }
}

fn close_small_gaps(
    lines_in_files: &mut IndexMap<String, Vec<FileLine>>,
    settings: &PostprocessSettings,
) {
    if settings.close_small_gaps {
        for lines in lines_in_files.values_mut().filter(|x| !x.is_empty()) {
            let mut useful_copy = lines.iter().map(|x| x.useful).collect::<Vec<_>>();
            for i in 1..lines.len() - 1 {
                let l = lines[i - 1].useful;
                let m = lines[i].useful;
                let r = lines[i + 1].useful;
                let both_l_and_r_support = l.min(r);
                useful_copy[i] = m.max(both_l_and_r_support);
            }
            for i in 0..lines.len() {
                if let Some(line) = lines.get_mut(i) {
                    line.useful = useful_copy[i];
                }
            }
        }
    }
}

pub async fn pp_color_lines(
    context_file_vec: &Vec<ContextFile>,
    files: Vec<Arc<PPFile>>,
    settings: &PostprocessSettings,
) -> IndexMap<String, Vec<FileLine>> {
    let mut lines_in_files = collect_lines_from_files(files, settings);
    convert_input_into_usefullness(context_file_vec, &mut lines_in_files, settings).await;
    downgrade_sub_symbols(&mut lines_in_files, settings);
    close_small_gaps(&mut lines_in_files, settings);
    lines_in_files
}

pub async fn postprocess_context_files(
    ctx: Arc<dyn PPContextTrait>,
    context_file_vec: &mut Vec<ContextFile>,
    _tokenizer: Option<Arc<Tokenizer>>,
    _tokens_limit: usize,
    _single_file_mode: bool,
    _settings: &PostprocessSettings,
) -> (Vec<ContextFile>, Vec<String>) {
    let mut files = Vec::new();
    let mut notes = Vec::new();
    for mut file in context_file_vec.iter().cloned() {
        if file.skip_pp && (!file.file_content.is_empty() || file.file_name.contains("://")) {
            file.file_rev
                .get_or_insert_with(|| official_text_hashing_function(&file.file_content));
            files.push(file);
            continue;
        }
        let text = if !file.file_content.is_empty() {
            std::mem::take(&mut file.file_content)
        } else {
            match ctx
                .read_file(&std::path::PathBuf::from(&file.file_name))
                .await
            {
                Ok(text) => text,
                Err(e) => {
                    warn!("Failed to load file {}: {}", file.file_name, e);
                    notes.push(format!("⚠️ Failed to load `{}`: {}", file.file_name, e));
                    continue;
                }
            }
        };
        file.file_rev = Some(official_text_hashing_function(&text));
        let start = file.line1.max(1);
        let end = if file.line2 == 0 {
            usize::MAX
        } else {
            file.line2
        };
        let mut last = 0;
        for (i, line) in text
            .split_inclusive('\n')
            .enumerate()
            .take(end)
            .skip(start - 1)
        {
            last = i + 1;
            file.file_content
                .push_str(&format!("{:4} | {}", last, line));
        }
        if last == 0 && !text.is_empty() {
            notes.push(format!(
                "⚠️ Requested range {}-{} outside `{}`",
                file.line1, file.line2, file.file_name
            ));
            continue;
        }
        file.line1 = if last == 0 { 0 } else { start };
        file.line2 = last;
        files.push(file);
    }
    (files, notes)
}
