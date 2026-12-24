#[derive(Default, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct CatOutput {
    pub files: Vec<CatFileOutput>,
    pub images: Vec<CatImageOutput>,
    pub errors: Vec<CatErrorOutput>,
}
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct CatFileOutput {
    pub path: String,
    pub line1: usize,
    pub line2: usize,
    pub content: String,
    pub total_lines: Option<usize>,
}
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct CatImageOutput {
    pub path: String,
    pub mime: String,
}
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct CatErrorOutput {
    pub path: Option<String>,
    pub error: String,
}

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use serde_json::Value;
use itertools::Itertools;

use tokio::sync::Mutex as AMutex;
use async_trait::async_trait;
use resvg::{tiny_skia, usvg};
use crate::at_commands::at_commands::AtCommandsContext;
use crate::at_commands::at_file::{file_repair_candidates, return_one_candidate_or_a_good_error};
use crate::tools::tools_description::{
    Tool, ToolDesc, ToolSource, ToolSourceType, json_schema_from_params,
};
use crate::call_validation::{ChatMessage, ChatContent, ContextEnum, ContextFile};
use crate::editor_link::EditorNote;
use crate::files_correction::{
    canonical_path, correct_to_nearest_dir_path, get_project_dirs,
    preprocess_path_for_normalization,
};
use crate::files_in_workspace::{
    check_file_privacy_for_model_context, get_requested_file_text, ls_files_limited,
    prepare_model_file_read_context, RequestedText,
};
use crate::scratchpads::multimodality::MultimodalElement;
use crate::knowledge_index::format_related_memories_section;
use crate::tools::scope_utils::{
    filter_filename_candidates, format_scope_notices,
    list_scoped_files_under_dir_limited_for_model_context,
    resolve_existing_path_with_execution_scope_for_model_context,
};
use crate::tools::native_enrichment::{workspace_roots, NativeReferences};

use refact_core::image_policy::{resize_to_policy, ImagePolicy};

pub struct ToolCat {
    pub config_path: String,
}

const CAT_MAX_IMAGES_CNT: usize = 10;
const CAT_MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
const CAT_EXPANSION_PROBE_FACTOR: usize = 4;

struct CatLimits {
    max_input_paths: usize,
    max_expanded_files: usize,
    max_file_bytes: usize,
}

impl CatLimits {
    fn current() -> Self {
        let settings = crate::runtime_settings::current();
        Self {
            max_input_paths: settings.cat_max_input_paths,
            max_expanded_files: settings.cat_max_expanded_files,
            max_file_bytes: settings.cat_max_file_bytes,
        }
    }
}

type CatLineRange = (usize, usize);

#[derive(Debug, Clone, PartialEq, Eq)]
struct CatPathRequest {
    path: String,
    line_range: Option<CatLineRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatResolvedSource {
    ExplicitFile,
    DirectoryExpansion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CatResolvedPath {
    path: String,
    line_range: Option<CatLineRange>,
    source: CatResolvedSource,
}

fn parse_cat_args(
    args: &HashMap<String, Value>,
    max_input_paths: usize,
) -> Result<(Vec<CatPathRequest>, Vec<String>), String> {
    fn try_parse_line_range(s: &str) -> Result<Option<(usize, usize)>, String> {
        let s = s.trim();

        // Try parsing as a single number (like "10")
        if let Ok(n) = s.parse::<usize>() {
            return Ok(Some((n, n)));
        }

        // Try parsing as a range (like "10-20")
        if s.contains('-') {
            let parts = s.split('-').collect::<Vec<_>>();
            if parts.len() == 2 {
                if let Ok(start) = parts[0].trim().parse::<usize>() {
                    if let Ok(end) = parts[1].trim().parse::<usize>() {
                        if start > end {
                            return Err(format!(
                                "Start line ({}) cannot be greater than end line ({})",
                                start, end
                            ));
                        }
                        return Ok(Some((start, end)));
                    }
                }
            }
        }

        Ok(None) // Not a line range - likely a Windows path
    }

    let raw_paths = match args.get("paths") {
        Some(Value::String(s)) => s
            .split(",")
            .map(|x| x.trim().to_string())
            .collect::<Vec<_>>(),
        Some(v) => return Err(format!("argument `paths` is not a string: {:?}", v)),
        None => return Err("Missing argument `paths`".to_string()),
    };

    let mut paths = Vec::new();

    for path_str in raw_paths {
        let (file_path, range) = if let Some(colon_pos) = path_str.rfind(':') {
            match try_parse_line_range(&path_str[colon_pos + 1..])? {
                Some((start, end)) => {
                    (path_str[..colon_pos].trim().to_string(), Some((start, end)))
                }
                None => (path_str, None),
            }
        } else {
            (path_str, None)
        };
        paths.push(CatPathRequest {
            path: file_path,
            line_range: range,
        });
    }

    if paths.len() > max_input_paths {
        return Err(format!(
            "Requested {} paths, exceeding cat_max_input_paths ({max_input_paths})",
            paths.len()
        ));
    }

    let symbols = match args.get("symbols") {
        Some(Value::String(s)) => {
            if s == "*" {
                vec![]
            } else {
                s.split(",")
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
            }
        }
        Some(v) => return Err(format!("argument `symbols` is not a string: {:?}", v)),
        None => vec![],
    };

    Ok((paths, symbols))
}

#[async_trait]
impl Tool for ToolCat {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "cat".to_string(),
            display_name: "Cat".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: true,
            description: "Like cat in console, but better: it can read multiple files and images. Prefer to open full files.".to_string(),
            input_schema: json_schema_from_params(&[("paths", "string", "Comma separated file names or directories: dir1/file1.ext,dir3/dir4.")], &["paths"]),
            output_schema: Some(refact_tool_api::tool_output::output_schema_for::<CatOutput>()),
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let mut corrections = false;
        let limits = CatLimits::current();
        let (paths, symbols) = parse_cat_args(args, limits.max_input_paths)?;
        let (gcx, execution_scope, current_model, memory_reader) = {
            let cgcx = ccx.lock().await;
            (
                cgcx.app.gcx.clone(),
                cgcx.execution_scope.clone(),
                cgcx.current_model.clone(),
                crate::tools::tool_task_memory::related_memory_access_context(
                    cgcx.task_meta.as_ref(),
                ),
            )
        };
        if let Some(scope) = execution_scope.as_ref() {
            scope.ensure_active_root()?;
        }
        let (
            filenames_present,
            symbols_not_found,
            not_found_messages,
            context_enums,
            multimodal,
            scope_notices,
            editor_notes,
            mut output,
        ) = paths_and_symbols_to_cat_with_path_ranges(ccx.clone(), paths, symbols, &limits).await?;

        let mut content = format_scope_notices(&scope_notices);
        if !editor_notes.is_empty() {
            content.push_str(&format!(
                "Open in the editor:\n{}\n\n",
                editor_notes
                    .iter()
                    .map(|note| &note.text)
                    .unique()
                    .join("\n")
            ));
        }
        if !filenames_present.is_empty() {
            content.push_str(&format!(
                "Paths found:\n{}\n\n",
                filenames_present
                    .iter()
                    .unique()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            if !symbols_not_found.is_empty() {
                content.push_str(&format!(
                    "Symbols not found in the {} files:\n{}\n\n",
                    filenames_present.len(),
                    symbols_not_found.join("\n")
                ));
                corrections = true;
            }
        }
        if !not_found_messages.is_empty() {
            content.push_str(&format!(
                "Problems:\n{}\n\n",
                not_found_messages.join("\n\n")
            ));
            corrections = true;
        }
        if content.is_empty() {
            content = "No files or symbols found matching the request.".to_string();
        }

        let mut results: Vec<ContextEnum> = context_enums
            .into_iter()
            .map(|ctx| {
                if let ContextEnum::ContextFile(mut cf) = ctx {
                    // Only the editor's text comes along; postprocessing reads the rest on disk.
                    cf.skip_pp = cf.file_content.is_empty();
                    ContextEnum::ContextFile(cf)
                } else {
                    ctx
                }
            })
            .collect();

        let roots = workspace_roots(&gcx, execution_scope.as_ref());
        let mut references = NativeReferences::new();
        for result in &results {
            if let ContextEnum::ContextFile(file) = result {
                references.add_context_file(file, &roots, "read", "cat");
            }
        }

        // Append related memories (short form) based on involved file paths.
        // This is fast: uses in-memory KnowledgeIndex only.
        let related_section = {
            let gcx = ccx.lock().await.app.gcx.clone();
            let idx_arc = { gcx.knowledge_index.clone() };
            let idx_guard = idx_arc.lock().await;
            let mut cards = idx_guard.related_for_files(&filenames_present, 8);
            if cards.is_empty() {
                cards = idx_guard.related_for_related_files(&filenames_present, 8);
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

        let chat_content = if multimodal.is_empty() {
            ChatContent::SimpleText(content)
        } else {
            ChatContent::Multimodal(
                [
                    vec![MultimodalElement {
                        m_type: "text".to_string(),
                        m_content: content,
                    }],
                    multimodal,
                ]
                .concat(),
            )
        };

        let mut tool_message = ChatMessage {
            role: "tool".to_string(),
            content: match chat_content {
                ChatContent::SimpleText(t) => {
                    ChatContent::SimpleText(format!("{}{}", t, related_section))
                }
                ChatContent::Multimodal(mut mm) => {
                    if !related_section.is_empty() {
                        mm.push(MultimodalElement {
                            m_type: "text".to_string(),
                            m_content: related_section,
                        });
                    }
                    ChatContent::Multimodal(mm)
                }
                other => other,
            },
            tool_calls: None,
            tool_call_id: tool_call_id.clone(),
            pending_reads: editor_notes
                .into_iter()
                .filter_map(|note| note.read)
                .collect(),
            ..Default::default()
        };
        output
            .errors
            .extend(not_found_messages.iter().map(|error| CatErrorOutput {
                path: None,
                error: error.clone(),
            }));
        tool_message.extra.insert(
            refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
            serde_json::to_value(output).unwrap(),
        );
        references.attach(&mut tool_message);
        results.push(ContextEnum::ChatMessage(tool_message));

        Ok((corrections, results))
    }
}

// todo: we can extract if from pipe, however PathBuf does not implement it
fn get_file_type(path: &PathBuf) -> String {
    let extension = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    if ["png", "svg", "jpeg"].contains(&extension.as_str()) {
        return format!("image/{extension}");
    }
    if ["jpg", "JPG", "JPEG"].contains(&extension.as_str()) {
        return "image/jpeg".to_string();
    }
    return "text".to_string();
}

async fn load_image(
    path: &String,
    f_type: &String,
    image_policy: &ImagePolicy,
    allow_external_svg_images: bool,
) -> Result<MultimodalElement, String> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|error| format!("{} image metadata failed: {}", path, error))?;
    if metadata.len() > CAT_MAX_IMAGE_BYTES {
        return Err(format!(
            "{} image exceeds the {} byte input limit",
            path, CAT_MAX_IMAGE_BYTES
        ));
    }
    let extension = path.split(".").last().unwrap().to_string();
    let mut f_type = f_type.clone();

    let data = match f_type.as_str() {
        "image/png" | "image/jpeg" => {
            let bytes = tokio::fs::read(path)
                .await
                .map_err(|_| format!("{} image read failed", path))?;
            let (data, resized_mime) = resize_to_policy(&bytes, &f_type, image_policy)
                .map_err(|error| format!("{} {}", path, error.to_ascii_lowercase()))?;
            f_type = resized_mime;
            Ok(data)
        }
        "image/svg" => {
            f_type = "image/png".to_string();
            let tree = {
                let mut opt = usvg::Options::default();
                opt.resources_dir = tokio::fs::canonicalize(&path)
                    .await
                    .ok()
                    .and_then(|p| p.parent().map(|p| p.to_path_buf()));
                if !allow_external_svg_images {
                    opt.image_href_resolver.resolve_string = Box::new(|_, _| None);
                }
                opt.fontdb_mut().load_system_fonts();

                let svg_data = tokio::fs::read(&path)
                    .await
                    .map_err(|e| format!("{} svg read failed: {}", path, e))?;
                usvg::Tree::from_data(&svg_data, &opt)
                    .map_err(|e| format!("{} svg parse failed: {}", path, e))?
            };

            let mut pixmap_size = tree.size().to_int_size();
            let scale_factor = image_policy.preferred_side.min(image_policy.max_side) as f32
                / std::cmp::max(pixmap_size.width(), pixmap_size.height()) as f32;
            if scale_factor < 1.0 {
                let (nwidth, nheight) = (
                    pixmap_size.width() as f32 * scale_factor,
                    pixmap_size.height() as f32 * scale_factor,
                );
                pixmap_size = tiny_skia::IntSize::from_wh(nwidth as u32, nheight as u32)
                    .ok_or_else(|| format!("{} invalid svg dimensions", path))?;
            }
            let mut pixmap = tiny_skia::Pixmap::new(pixmap_size.width(), pixmap_size.height())
                .ok_or_else(|| format!("{} pixmap creation failed", path))?;

            resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());
            pixmap
                .encode_png()
                .map_err(|_| format!("{} encode_png failed", path))
        }
        _ => Err(format!(
            "Unsupported image format (extension): {}",
            extension
        )),
    }?;

    let m_content = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &data);

    MultimodalElement::new(f_type.clone(), m_content)
}

fn cat_resolved_path_key(path: &str) -> String {
    refact_core::chat_types::normalize_file_name(path.to_string())
}

fn rebuild_cat_seen_by_path(
    resolved_paths: &[CatResolvedPath],
    seen_by_path: &mut HashMap<String, Vec<usize>>,
) {
    seen_by_path.clear();
    for (index, resolved_path) in resolved_paths.iter().enumerate() {
        seen_by_path
            .entry(cat_resolved_path_key(&resolved_path.path))
            .or_default()
            .push(index);
    }
}

fn remove_cat_resolved_paths(
    resolved_paths: &mut Vec<CatResolvedPath>,
    seen_by_path: &mut HashMap<String, Vec<usize>>,
    indices_to_remove: HashSet<usize>,
) {
    if indices_to_remove.is_empty() {
        return;
    }

    let mut index = 0;
    resolved_paths.retain(|_| {
        let keep = !indices_to_remove.contains(&index);
        index += 1;
        keep
    });
    rebuild_cat_seen_by_path(resolved_paths, seen_by_path);
}

fn push_cat_resolved_path(
    resolved_paths: &mut Vec<CatResolvedPath>,
    seen_by_path: &mut HashMap<String, Vec<usize>>,
    incoming: CatResolvedPath,
) {
    let key = cat_resolved_path_key(&incoming.path);
    if let Some(indices) = seen_by_path.get(&key).cloned() {
        let has_explicit = indices
            .iter()
            .any(|index| resolved_paths[*index].source == CatResolvedSource::ExplicitFile);
        if incoming.source == CatResolvedSource::DirectoryExpansion && has_explicit {
            return;
        }

        if incoming.source == CatResolvedSource::ExplicitFile && !has_explicit {
            let indices_to_remove = indices
                .iter()
                .copied()
                .filter(|index| {
                    resolved_paths[*index].source == CatResolvedSource::DirectoryExpansion
                })
                .collect::<HashSet<_>>();
            remove_cat_resolved_paths(resolved_paths, seen_by_path, indices_to_remove);
            let index = resolved_paths.len();
            resolved_paths.push(incoming);
            seen_by_path.entry(key).or_default().push(index);
            return;
        }

        for index in &indices {
            let existing = &mut resolved_paths[*index];
            if existing.line_range == incoming.line_range {
                if existing.source == CatResolvedSource::DirectoryExpansion
                    && incoming.source == CatResolvedSource::ExplicitFile
                {
                    existing.source = CatResolvedSource::ExplicitFile;
                }
                return;
            }
        }

        if let Some(incoming_range) = incoming.line_range {
            for index in &indices {
                let existing = &mut resolved_paths[*index];
                if existing.line_range.is_none() {
                    existing.line_range = Some(incoming_range);
                    if incoming.source == CatResolvedSource::ExplicitFile {
                        existing.source = CatResolvedSource::ExplicitFile;
                    }
                    return;
                }
            }
        } else if indices
            .iter()
            .any(|index| resolved_paths[*index].line_range.is_some())
        {
            return;
        }
    }

    let index = resolved_paths.len();
    resolved_paths.push(incoming);
    seen_by_path.entry(key).or_default().push(index);
}

fn push_cat_resolved_file(
    resolved_paths: &mut Vec<CatResolvedPath>,
    seen_by_path: &mut HashMap<String, Vec<usize>>,
    path: String,
    line_range: Option<CatLineRange>,
    source: CatResolvedSource,
) {
    push_cat_resolved_path(
        resolved_paths,
        seen_by_path,
        CatResolvedPath {
            path,
            line_range,
            source,
        },
    );
}

async fn paths_and_symbols_to_cat_with_path_ranges(
    ccx: Arc<AMutex<AtCommandsContext>>,
    paths: Vec<CatPathRequest>,
    arg_symbols: Vec<String>,
    limits: &CatLimits,
) -> Result<
    (
        Vec<String>,
        Vec<String>,
        Vec<String>,
        Vec<ContextEnum>,
        Vec<MultimodalElement>,
        Vec<String>,
        Vec<EditorNote>,
        CatOutput,
    ),
    String,
> {
    let mut output = CatOutput::default();
    let (gcx, top_n, execution_scope, abort_flag, current_model) = {
        let cgcx = ccx.lock().await;
        (
            cgcx.app.gcx.clone(),
            cgcx.top_n,
            cgcx.execution_scope.clone(),
            cgcx.abort_flag.clone(),
            cgcx.current_model.clone(),
        )
    };
    let image_policy =
        match crate::global_context::try_load_caps_quickly_if_not_present(gcx.clone(), 0).await {
            Ok(caps) => crate::caps::resolve_chat_model(caps, &current_model)
                .map(|model| ImagePolicy::for_model(&model.base))
                .unwrap_or_default(),
            Err(_) => ImagePolicy::default(),
        };
    let aborted = || abort_flag.load(std::sync::atomic::Ordering::Relaxed);
    let mut not_found_messages = vec![];
    let mut scope_notices = vec![];
    let mut editor_notes = vec![];
    let mut resolved_paths = vec![];
    let mut seen_by_path = HashMap::new();
    let mut expanded_files_count: usize = 0;
    let admit_directory = |count: usize, truncated: bool| {
        if truncated || count > limits.max_expanded_files {
            return Err(format!(
                "Directory expansion exceeds the scan or cat_max_expanded_files limit ({}); select fewer files",
                limits.max_expanded_files
            ));
        }
        Ok(())
    };
    let expansion_probe_budget = limits
        .max_expanded_files
        .saturating_mul(CAT_EXPANSION_PROBE_FACTOR)
        .saturating_add(1);

    for request in paths {
        if aborted() {
            break;
        }
        let line_range = request.line_range;
        let p = request.path;
        if execution_scope
            .as_ref()
            .map(|scope| scope.is_enforced())
            .unwrap_or(false)
        {
            match resolve_existing_path_with_execution_scope_for_model_context(
                gcx.clone(),
                execution_scope.as_ref(),
                &p,
            )
            .await
            {
                Ok(Some(resolved)) => {
                    if resolved.path.is_file() {
                        if let Err(error) = crate::privacy::filename_filter::check_path(
                            &gcx,
                            &current_model,
                            &resolved.path,
                        ) {
                            not_found_messages.push(error);
                            continue;
                        }
                    }
                    scope_notices.extend(resolved.notices);
                    if resolved.path.is_dir() {
                        match list_scoped_files_under_dir_limited_for_model_context(
                            gcx.clone(),
                            &resolved.path,
                            false,
                            expansion_probe_budget,
                            Some(&abort_flag),
                        )
                        .await
                        {
                            Ok(mut listing) => {
                                filter_filename_candidates(
                                    &mut listing.files,
                                    &gcx,
                                    &current_model,
                                    PathBuf::as_path,
                                );
                                admit_directory(
                                    expanded_files_count + listing.files.len(),
                                    listing.truncated,
                                )?;
                                for file in listing.files {
                                    let file_str = file.to_string_lossy().to_string();
                                    push_cat_resolved_file(
                                        &mut resolved_paths,
                                        &mut seen_by_path,
                                        file_str,
                                        line_range,
                                        CatResolvedSource::DirectoryExpansion,
                                    );
                                    expanded_files_count += 1;
                                }
                            }
                            Err(e) => not_found_messages.push(e),
                        }
                    } else if resolved.path.is_file() {
                        let file_str = resolved.path.to_string_lossy().to_string();
                        push_cat_resolved_file(
                            &mut resolved_paths,
                            &mut seen_by_path,
                            file_str,
                            line_range,
                            CatResolvedSource::ExplicitFile,
                        );
                    } else {
                        not_found_messages.push(format!(
                            "Path '{}' is not a file or directory",
                            resolved.path.display()
                        ));
                    }
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    not_found_messages.push(e);
                    continue;
                }
            }
        }

        let path = if PathBuf::from(&p).is_absolute() {
            canonical_path(p).to_string_lossy().to_string()
        } else {
            preprocess_path_for_normalization(p)
        };

        let candidates_file = file_repair_candidates(gcx.clone(), &path, top_n, false).await;
        let candidates_dir = correct_to_nearest_dir_path(gcx.clone(), &path, false, top_n).await;

        if !candidates_file.is_empty() || candidates_dir.is_empty() {
            let file_path = match return_one_candidate_or_a_good_error(
                gcx.clone(),
                &path,
                &candidates_file,
                &get_project_dirs(gcx.clone()).await,
                false,
            )
            .await
            {
                Ok(f) => f,
                Err(e) => {
                    not_found_messages.push(e);
                    continue;
                }
            };
            push_cat_resolved_file(
                &mut resolved_paths,
                &mut seen_by_path,
                file_path,
                line_range,
                CatResolvedSource::ExplicitFile,
            );
        } else {
            let candidate = match return_one_candidate_or_a_good_error(
                gcx.clone(),
                &path,
                &candidates_dir,
                &get_project_dirs(gcx.clone()).await,
                true,
            )
            .await
            {
                Ok(f) => f,
                Err(e) => {
                    not_found_messages.push(e);
                    continue;
                }
            };
            let path_buf = PathBuf::from(candidate);
            let indexing_everywhere =
                crate::files_blocklist::reload_indexing_everywhere_if_needed(gcx.clone()).await;
            let mut listing = ls_files_limited(
                &indexing_everywhere,
                &path_buf,
                false,
                expansion_probe_budget,
                Some(&abort_flag),
            )?;
            filter_filename_candidates(&mut listing.files, &gcx, &current_model, PathBuf::as_path);
            admit_directory(
                expanded_files_count + listing.files.len(),
                listing.truncated,
            )?;
            for file in listing.files {
                let file_str = file.to_string_lossy().to_string();
                push_cat_resolved_file(
                    &mut resolved_paths,
                    &mut seen_by_path,
                    file_str,
                    line_range,
                    CatResolvedSource::DirectoryExpansion,
                );
                expanded_files_count += 1;
            }
        }
    }

    let read_context = prepare_model_file_read_context(gcx.clone(), current_model).await;
    {
        let mut allowed_paths: Vec<CatResolvedPath> = Vec::with_capacity(resolved_paths.len());
        for request in resolved_paths.into_iter() {
            let path_buf = PathBuf::from(&request.path);
            if check_file_privacy_for_model_context(gcx.clone(), &path_buf)
                .await
                .is_err()
            {
                continue;
            }
            if let Err(error) = read_context.check_filename(&gcx, &path_buf) {
                if request.source == CatResolvedSource::ExplicitFile {
                    not_found_messages.push(error);
                }
                continue;
            }
            allowed_paths.push(request);
        }
        resolved_paths = allowed_paths;
        rebuild_cat_seen_by_path(&resolved_paths, &mut seen_by_path);
    }

    let mut context_enums = vec![];
    let mut symbols_found = HashSet::<String>::new();
    let mut symbols_not_found = vec![];
    let mut filenames_present = vec![];
    let mut multimodal: Vec<MultimodalElement> = vec![];

    let codegraph_opt = if aborted() {
        None
    } else {
        gcx.codegraph.lock().await.clone()
    };
    if let Some(service) = &codegraph_opt {
        for request in resolved_paths.iter() {
            let p = &request.path;
            let line_range = request.line_range;

            let doc_syms = service.doc_defs(p).await.unwrap_or_default();
            // s.name() means the last part of the path
            // symbols.contains means exact match in comma-separated list
            let mut syms_def_in_this_file = vec![];
            for looking_for in arg_symbols.iter() {
                let colon_colon_looking_for = format!("::{}", looking_for.trim());
                let mut found_in_this_file = false;
                for x in doc_syms.iter() {
                    if x.path().ends_with(colon_colon_looking_for.as_str()) {
                        syms_def_in_this_file.push(x.clone());
                        found_in_this_file = true;
                    }
                }
                if found_in_this_file {
                    symbols_found.insert(looking_for.clone());
                }
            }

            for sym in syms_def_in_this_file {
                let sym_start = sym.full_line1();
                let sym_end = sym.full_line2();

                // If line range is specified, check overlap
                let (start_line, end_line) = match line_range {
                    Some((start, end)) => {
                        // If symbol doesn't overlap with requested line range, skip it
                        if end < sym_start || start > sym_end {
                            // Symbol is completely outside requested range
                            continue;
                        }
                        // Show the intersection of symbol range and requested range
                        (start.max(sym_start), end.min(sym_end))
                    }
                    None => (sym_start, sym_end),
                };

                let cf = ContextFile {
                    file_name: refact_core::chat_types::normalize_file_name(p.clone()),
                    file_content: "".to_string(),
                    line1: start_line,
                    line2: end_line,
                    file_rev: None,
                    symbols: vec![sym.path_drop0()],
                    gradient_type: 5,
                    usefulness: 100.0,
                    skip_pp: true,
                };
                context_enums.push(ContextEnum::ContextFile(cf));
            }
        }
    }

    for looking_for in arg_symbols.iter() {
        if !symbols_found.contains(looking_for) {
            symbols_not_found.push(looking_for.clone());
        }
    }

    let filenames_got_symbols_for = context_enums
        .iter()
        .filter_map(|x| {
            if let ContextEnum::ContextFile(cf) = x {
                Some(cf.file_name.clone())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    let mut image_counter = 0;
    for request in resolved_paths
        .iter()
        .filter(|request| !filenames_got_symbols_for.contains(&request.path))
    {
        if aborted() {
            break;
        }
        let p = &request.path;
        let line_range = request.line_range;

        let path_buf = PathBuf::from(p);
        if let Err(error) = read_context.check_filename(&gcx, &path_buf) {
            if request.source == CatResolvedSource::ExplicitFile {
                not_found_messages.push(error);
            }
            continue;
        }
        if let Err(e) = check_file_privacy_for_model_context(gcx.clone(), &path_buf).await {
            not_found_messages.push(format!("{}: {}", p, e));
            continue;
        }

        // don't have symbols for these, so we need to mention them as files, without a symbol, analog of @file
        let f_type = get_file_type(&path_buf);

        if f_type.starts_with("image/") {
            filenames_present.push(p.clone());
            image_counter += 1;
            if image_counter > CAT_MAX_IMAGES_CNT {
                return Err(format!(
                    "Too many images for one cat call (limit: {CAT_MAX_IMAGES_CNT})"
                ));
            }
            match load_image(
                p,
                &f_type,
                &image_policy,
                !crate::privacy::filename_filter::is_enabled(&gcx),
            )
            .await
            {
                Ok(mm) => {
                    output.images.push(CatImageOutput {
                        path: p.clone(),
                        mime: mm.m_type.clone(),
                    });
                    multimodal.push(mm);
                }
                Err(e) => {
                    not_found_messages.push(format!("{}: {}", p, e));
                }
            }
        } else {
            match get_requested_file_text(
                gcx.clone(),
                &path_buf,
                &read_context,
                limits.max_file_bytes,
            )
            .await
            {
                Ok(RequestedText {
                    text,
                    from_editor,
                    note,
                }) => {
                    editor_notes.extend(note);
                    if from_editor && text.is_empty() {
                        // An empty context file would be filled from disk.
                        editor_notes.push(EditorNote {
                            text: format!("{p} is empty."),
                            read: crate::file_activity::empty_read(&path_buf),
                        });
                        filenames_present.push(p.clone());
                        continue;
                    }
                    let total_lines = text.lines().count();
                    let (start_line, end_line) = match line_range {
                        Some((start, end)) => {
                            let start = start.max(1);
                            let end = end.min(total_lines).max(start);
                            if start > total_lines {
                                not_found_messages.push(format!(
                                    "⚠️ line {} is beyond file end ({} lines). 💡 Use cat('{}:1-{}')",
                                    start, total_lines, p, total_lines
                                ));
                                continue;
                            }
                            (start, end)
                        }
                        None => (1, total_lines),
                    };

                    output.files.push(CatFileOutput {
                        path: refact_core::chat_types::normalize_file_name(p.clone()),
                        line1: start_line,
                        line2: end_line,
                        content: text
                            .split_inclusive('\n')
                            .skip(start_line.saturating_sub(1))
                            .take(end_line.saturating_sub(start_line).saturating_add(1))
                            .collect(),
                        total_lines: Some(total_lines),
                    });
                    let cf = ContextFile {
                        file_name: refact_core::chat_types::normalize_file_name(p.clone()),
                        file_content: if from_editor { text } else { String::new() },
                        line1: start_line,
                        line2: end_line,
                        file_rev: None,
                        symbols: vec![],
                        gradient_type: 5,
                        usefulness: 100.0,
                        skip_pp: true,
                    };
                    context_enums.push(ContextEnum::ContextFile(cf));
                }
                Err(e) => {
                    if e.contains("byte search limit") {
                        return Err(format!(
                            "{p} exceeds cat_max_file_bytes ({})",
                            limits.max_file_bytes
                        ));
                    } else {
                        not_found_messages.push(format!("{}: {}", p, e));
                    }
                }
            }
        }
    }
    for cf in context_enums.iter_mut().filter_map(|ctx| match ctx {
        ContextEnum::ContextFile(cf) if !cf.symbols.is_empty() => Some(cf),
        _ => None,
    }) {
        let RequestedText {
            text,
            from_editor,
            note,
        } = get_requested_file_text(
            gcx.clone(),
            &PathBuf::from(&cf.file_name),
            &read_context,
            limits.max_file_bytes,
        )
        .await?;
        editor_notes.extend(note);
        output.files.push(CatFileOutput {
            path: cf.file_name.clone(),
            line1: cf.line1,
            line2: cf.line2,
            content: text
                .split_inclusive('\n')
                .skip(cf.line1.saturating_sub(1))
                .take(cf.line2.saturating_sub(cf.line1).saturating_add(1))
                .collect(),
            total_lines: Some(text.lines().count()),
        });
        if from_editor {
            cf.file_content = text;
        }
    }
    for cf in context_enums.iter().filter_map(|x| {
        if let ContextEnum::ContextFile(cf) = x {
            Some(cf)
        } else {
            None
        }
    }) {
        filenames_present.push(cf.file_name.clone());
    }
    Ok((
        filenames_present,
        symbols_not_found,
        not_found_messages,
        context_enums,
        multimodal,
        scope_notices,
        editor_notes,
        output,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;

    async fn ccx_for_root(root: &std::path::Path) -> Arc<AMutex<AtCommandsContext>> {
        ccx_for_root_with_blocked(root, vec![]).await
    }

    async fn ccx_for_root_with_blocked(
        root: &std::path::Path,
        blocked: Vec<String>,
    ) -> Arc<AMutex<AtCommandsContext>> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![canonical_path(root.to_string_lossy())];
        crate::privacy::save_privacy_policy(
            gcx.clone(),
            refact_privacy::PrivacyPolicy {
                blocked,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                AppState::from_gcx(gcx).await,
                4096,
                20,
                false,
                vec![],
                "test-chat".to_string(),
                None,
                "test-model".to_string(),
                None,
                None,
            )
            .await,
        ))
    }

    async fn ccx_for_root_as_agent(
        root: &std::path::Path,
        agent_id: Option<&str>,
    ) -> Arc<AMutex<AtCommandsContext>> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![canonical_path(root.to_string_lossy())];
        Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                AppState::from_gcx(gcx).await,
                4096,
                20,
                false,
                vec![],
                "test-chat".to_string(),
                None,
                "test-model".to_string(),
                Some(crate::chat::types::TaskMeta {
                    task_id: "task-1".to_string(),
                    role: "agents".to_string(),
                    agent_id: agent_id.map(str::to_string),
                    ..Default::default()
                }),
                None,
            )
            .await,
        ))
    }

    fn cat_args(paths: String) -> HashMap<String, Value> {
        HashMap::from_iter([("paths".to_string(), Value::String(paths))])
    }

    fn normalized(path: &std::path::Path) -> String {
        // Mirror the production path pipeline: canonical_path resolves platform
        // quirks (Windows 8.3 short names like RUNNER~1, symlinked /tmp on macOS)
        // exactly like tool_cat does before emitting context files.
        let canonical = crate::files_correction::canonical_path(path.to_string_lossy().to_string());
        refact_core::chat_types::normalize_file_name(canonical.to_string_lossy().to_string())
    }

    fn context_file_ranges(results: &[ContextEnum]) -> Vec<(String, usize, usize)> {
        results
            .iter()
            .filter_map(|item| match item {
                ContextEnum::ContextFile(file) => {
                    Some((file.file_name.clone(), file.line1, file.line2))
                }
                _ => None,
            })
            .collect()
    }

    fn tool_text(results: &[ContextEnum]) -> String {
        results
            .iter()
            .filter_map(|item| match item {
                ContextEnum::ChatMessage(message) => match &message.content {
                    ChatContent::SimpleText(text) => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn tool_enrichment(results: &[ContextEnum]) -> refact_chat_api::ToolEnrichment {
        results
            .iter()
            .find_map(|item| match item {
                ContextEnum::ChatMessage(message) if message.role == "tool" => {
                    refact_chat_api::tool_enrichment_from_extra(&message.extra)
                }
                _ => None,
            })
            .expect("tool enrichment")
    }

    fn write_lines(path: &std::path::Path, lines: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = (1..=lines)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(path, format!("{content}\n")).unwrap();
    }

    async fn run_cat(ccx: Arc<AMutex<AtCommandsContext>>, paths: String) -> Vec<ContextEnum> {
        let mut tool = ToolCat {
            config_path: String::new(),
        };
        let (_, results) = tool
            .tool_execute(ccx, &"cat-call".to_string(), &cat_args(paths))
            .await
            .unwrap();
        results
    }

    #[tokio::test]
    async fn cat_keeps_complete_long_files_and_explicit_spans() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("long.rs");
        let middle = "body\r\n".repeat(5_001);
        let full = format!("start\n{middle}end");
        std::fs::write(&file, &full).unwrap();
        let ccx = ccx_for_root(dir.path()).await;
        for (suffix, start, end, expected) in [
            ("", 1, 5_003, full.as_str()),
            (":2-5002", 2, 5_002, middle.as_str()),
        ] {
            let results = run_cat(ccx.clone(), format!("{}{suffix}", file.display())).await;
            assert_eq!(
                context_file_ranges(&results),
                [(normalized(&file), start, end)]
            );
            let ContextEnum::ChatMessage(message) = results.last().unwrap() else {
                panic!("expected cat result");
            };
            let record = &message.extra[refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY];
            assert_eq!(record["files"][0]["content"].as_str(), Some(expected));
        }
        let results = run_cat(ccx, format!("{}:6000-7000", file.display())).await;
        assert!(context_file_ranges(&results).is_empty());
        assert!(tool_text(&results).contains("beyond file end"));
    }

    #[test]
    fn cat_refuses_excess_requests_instead_of_returning_a_prefix() {
        let error = parse_cat_args(&cat_args("a,b,c".into()), 2).unwrap_err();
        assert!(error.contains("cat_max_input_paths"));
    }

    #[tokio::test]
    async fn cat_rejects_excess_directory_expansion_instead_of_selecting_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        write_lines(&src.join("first.rs"), 1);
        write_lines(&src.join("second.rs"), 1);
        let (paths, symbols) = parse_cat_args(&cat_args(src.display().to_string()), 1).unwrap();
        let limits = CatLimits {
            max_expanded_files: 1,
            ..CatLimits::current()
        };
        let result = paths_and_symbols_to_cat_with_path_ranges(
            ccx_for_root(dir.path()).await,
            paths,
            symbols,
            &limits,
        )
        .await;
        assert!(matches!(result, Err(error) if error.contains("cat_max_expanded_files")));
    }

    #[tokio::test]
    async fn tool_cat_duplicate_explicit_ranges_remain_distinct_and_ordered() {
        let temp = tempfile::Builder::new()
            .prefix("refact-tool-cat-")
            .tempdir()
            .unwrap();
        let file = temp.path().join("f.rs");
        write_lines(&file, 8);
        let ccx = ccx_for_root(temp.path()).await;

        let results = run_cat(
            ccx,
            format!(
                "{}:2-3,{}:6-7",
                file.to_string_lossy(),
                file.to_string_lossy()
            ),
        )
        .await;

        assert_eq!(
            context_file_ranges(&results),
            vec![(normalized(&file), 2, 3), (normalized(&file), 6, 7)]
        );
        let enrichment = tool_enrichment(&results);
        assert_eq!(enrichment.references.len(), 2);
        assert_eq!(enrichment.references[0].target, "f.rs");
        assert_eq!(enrichment.references[0].line1, Some(2));
        assert_eq!(enrichment.references[0].line2, Some(3));
        assert_eq!(enrichment.references[1].line1, Some(6));
        assert_eq!(enrichment.references[1].line2, Some(7));
        assert_eq!(enrichment.references[0].source.as_deref(), Some("cat"));
    }

    #[tokio::test]
    async fn tool_cat_blocked_file_is_never_disclosed() {
        let temp = tempfile::Builder::new()
            .prefix("refact-tool-cat-")
            .tempdir()
            .unwrap();
        let dir = temp.path().join("src");
        let visible = dir.join("visible.rs");
        let secret = dir.join("secret.rs");
        write_lines(&visible, 4);
        write_lines(&secret, 4);
        let ccx = ccx_for_root_with_blocked(temp.path(), vec!["*/secret.rs".to_string()]).await;

        let results = run_cat(
            ccx,
            format!("{},{}", dir.to_string_lossy(), secret.to_string_lossy()),
        )
        .await;

        let secret_norm = normalized(&secret);
        assert!(
            context_file_ranges(&results)
                .iter()
                .all(|(name, _, _)| name != &secret_norm),
            "blocked file leaked as a context file: {}",
            tool_text(&results)
        );
        let text = tool_text(&results);
        assert!(
            !text.contains("secret.rs"),
            "blocked file path leaked in text output: {}",
            text
        );
        let visible_norm = normalized(&visible);
        assert!(
            context_file_ranges(&results)
                .iter()
                .any(|(name, _, _)| name == &visible_norm),
            "visible file was unexpectedly dropped: {}",
            text
        );
    }

    #[tokio::test]
    async fn tool_cat_related_memories_respect_agent_namespace() {
        let temp = tempfile::tempdir().unwrap();
        // Seed the index with the same canonical spelling used by tool reads.
        let root = dunce::canonicalize(temp.path()).unwrap();
        let file = root.join("src/x.rs");
        write_lines(&file, 2);
        let task_memory = root.join(".refact/tasks/task-1/memories/private.md");
        std::fs::create_dir_all(task_memory.parent().unwrap()).unwrap();
        std::fs::write(
            &task_memory,
            format!(
                "---\ntitle: Agent Secret\ntask_id: task-1\nkind: finding\nnamespace: agent:A\nrelated_files: [{}]\n---\n\nsecret body",
                serde_json::to_string(&normalized(&file)).unwrap()
            ),
        )
        .unwrap();

        let ccx_b = ccx_for_root_as_agent(&root, Some("B")).await;
        let gcx = ccx_b.lock().await.app.gcx.clone();
        {
            let text = std::fs::read_to_string(&task_memory).unwrap();
            let (frontmatter, content_start) =
                crate::knowledge_graph::kg_structs::KnowledgeFrontmatter::parse(&text);
            assert!(content_start > 0, "fixture frontmatter must parse: {text}");
            let mut index = gcx.knowledge_index.lock().await;
            crate::knowledge_index::add_knowledge_frontmatter_to_index(
                &mut index,
                task_memory.clone(),
                &frontmatter,
                Some(&text[content_start..]),
            );
            index.mark_ready();
        }
        let output_b = tool_text(&run_cat(ccx_b, file.to_string_lossy().to_string()).await);
        assert!(!output_b.contains("Agent Secret"));
        assert!(!output_b.contains("private.md"));

        let ccx_a = ccx_for_root_as_agent(&root, Some("A")).await;
        let gcx = ccx_a.lock().await.app.gcx.clone();
        {
            let text = std::fs::read_to_string(&task_memory).unwrap();
            let (frontmatter, content_start) =
                crate::knowledge_graph::kg_structs::KnowledgeFrontmatter::parse(&text);
            assert!(content_start > 0, "fixture frontmatter must parse: {text}");
            let mut index = gcx.knowledge_index.lock().await;
            crate::knowledge_index::add_knowledge_frontmatter_to_index(
                &mut index,
                task_memory.clone(),
                &frontmatter,
                Some(&text[content_start..]),
            );
            index.mark_ready();
        }
        let output_a = tool_text(&run_cat(ccx_a, file.to_string_lossy().to_string()).await);
        assert!(output_a.contains("Agent Secret"), "{output_a}");
        assert!(output_a.contains("private.md"), "{output_a}");
    }
}
