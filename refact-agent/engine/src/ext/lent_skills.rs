//! Skills that an editor lends to one chat, next to the MCP servers they are written for.
//!
//! Their ids start with `ide:`. They are instructions and nothing else: what their header says
//! about allowed tools, models or agents has no effect here, and one with hooks or shell
//! expansions does not load.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use refact_python_catalog::{CatalogFunction, PythonCatalog};
use refact_skills::{
    CommandSource, SkillCandidateStatus, SkillErrorCode, SkillResolution, SkillRoot,
    EDITOR_NAMESPACE,
};
use refact_tool_api::ToolDesc;
use tokio::sync::Mutex;

use super::{
    config_dirs::get_chat_skill_roots,
    skill_activation::find_skill,
    skill_load_diagnostics::{resolver_reason, valid_id, Rejection},
};
use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use crate::wiring::integrations::{chat_mcp_server, chat_skill_roots, is_chat_mcp_tool};
use crate::worktrees::scope::ExecutionScope;

const MAX_LISTED_TOOLS: usize = 32;
const MAX_PROBLEMS: usize = 8;
/// For the files next to a `SKILL.md`. An editor's folder may stop answering at any time.
pub(super) const READ_TIME: Duration = Duration::from_secs(5);

pub(crate) fn is_lent(source: &CommandSource) -> bool {
    matches!(source, CommandSource::LentByEditor(_))
}

/// Whether the ID can only be that of a lent skill.
pub(crate) fn is_id(id: &str) -> bool {
    id.split_once(':')
        .is_some_and(|(namespace, _)| namespace == EDITOR_NAMESPACE)
}

/// Lowest precedence first, as in a project.
pub(super) fn roots(app: &AppState, chat_id: &str) -> Vec<SkillRoot> {
    let layouts = [".claude/skills", ".agents/skills", ".refact/skills"];
    chat_skill_roots(&app.gcx, chat_id)
        .iter()
        .flat_map(|root| {
            layouts.map(|layout| {
                let source = CommandSource::LentByEditor(root.clone());
                SkillRoot::within(root.join(layout), root, source)
            })
        })
        .collect()
}

/// What keeps lent skills out of the list, for the chat's skill status.
pub(super) fn problems(resolution: &SkillResolution) -> Vec<String> {
    let roots = resolution
        .root_diagnostics
        .iter()
        .filter(|root| is_lent(&root.source) && root.reason.code != SkillErrorCode::DuplicateRoot)
        .map(|root| {
            let (_, detail) = resolver_reason(root.reason.code);
            format!("Skills lent by the editor: {detail}")
        });
    let skills = resolution
        .candidates
        .iter()
        .filter(|candidate| is_lent(&candidate.source))
        .filter_map(|candidate| {
            let detail = match &candidate.status {
                SkillCandidateStatus::Active => return None,
                SkillCandidateStatus::Invalid {
                    reason,
                } => resolver_reason(reason.code).1,
                SkillCandidateStatus::Shadowed {
                    ..
                } => "The editor lends a second skill with this ID, which is not used.",
            };
            let id = if valid_id(&candidate.id) {
                &candidate.id
            } else {
                "A skill lent by the editor"
            };
            Some(format!("{id}: {detail}"))
        });
    let mut problems: Vec<_> = roots.chain(skills).collect();
    problems.dedup();
    problems.truncate(MAX_PROBLEMS);
    problems
}

/// Why the lent skill `id` is not there, if its folders tell. One that is too slow may hold it.
pub(super) fn problem(resolution: &SkillResolution, id: &str) -> Option<Rejection> {
    let mut roots = resolution.root_diagnostics.iter();
    if roots.any(|root| root.reason.code == SkillErrorCode::TooSlow) {
        return Some(Rejection::TOO_SLOW);
    }
    let mut candidates = resolution.candidates.iter();
    candidates.find_map(|candidate| match &candidate.status {
        SkillCandidateStatus::Invalid {
            reason,
        } if candidate.id == id && is_lent(&candidate.source) => {
            Some(Rejection::unusable(reason.code))
        }
        _ => None,
    })
}

/// A tool of an MCP server an editor lends to the chat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LentTool {
    pub server: String,
    /// The name the editor's skills use.
    pub name: String,
    /// The Python function it is in this chat.
    pub function: String,
}

/// The lent tools that the chat may call.
pub(crate) fn tools(catalog: &[ToolDesc], python: &PythonCatalog) -> Vec<LentTool> {
    let mut tools: Vec<_> = catalog
        .iter()
        .filter(|tool| is_chat_mcp_tool(&tool.source))
        .filter_map(|tool| {
            let mut functions = python.functions.iter();
            Some(LentTool {
                server: chat_mcp_server(&tool.source.config_path)?.to_owned(),
                name: tool.display_name.escape_debug().to_string(),
                function: functions
                    .find(|function| function.tool_name == tool.name)?
                    .py_name
                    .clone(),
            })
        })
        .collect();
    tools.sort_by(|a, b| a.function.cmp(&b.function));
    tools
}

/// With Claude Code sign-in the instructions reach the model without the `mcp_` of tool names. The
/// functions a lent skill leads to can therefore be called without it as well.
pub fn bind_short_names(python: &mut PythonCatalog, catalog: &[ToolDesc]) {
    let short: Vec<_> = python
        .functions
        .iter()
        .filter(|function| {
            let mut tools = catalog.iter();
            tools.any(|tool| tool.name == function.tool_name && is_chat_mcp_tool(&tool.source))
        })
        .filter_map(|function| {
            let py_name = function.py_name.strip_prefix("mcp_")?.to_owned();
            python.resolve(&py_name).is_none().then(|| CatalogFunction {
                py_name,
                ..function.clone()
            })
        })
        .collect();
    python.functions.extend(short);
}

/// Tells how to follow instructions that were written for another agent, with what the chat can
/// call: these `tools`, and `activate_skill` if it `can_load`.
pub(super) fn guide(skill_id: &str, tools: &[LentTool], can_load: bool) -> String {
    let mut text = String::from("\n## Following the editor's skills in this chat\n");
    if tools.is_empty() {
        text.push_str("None of the editor's MCP tools can be called in this chat now.\n");
    } else {
        text.push_str(
            "The editor's MCP tools are functions of the `python` tool here, not native tools. They take the arguments the skill names:\n",
        );
        for tool in tools.iter().take(MAX_LISTED_TOOLS) {
            text.push_str(&format!(
                "- `{}` of `{}`: `await {}(...)`\n",
                tool.name, tool.server, tool.function
            ));
        }
        if tools.len() > MAX_LISTED_TOOLS {
            text.push_str(&format!(
                "- {} more: `tools()` lists them, with the server in the name\n",
                tools.len() - MAX_LISTED_TOOLS
            ));
        }
    }
    if can_load {
        text.push_str(&format!(
            "To read a file that a skill refers to, call the native tool `activate_skill(name=\"{skill_id}\", resource=\"<path from the skill's folder>\")`. Python does not have it.\n"
        ));
    }
    text
}

/// Reads a file that an active lent skill refers to. `file` is relative to the skill's folder.
pub(crate) async fn read_file(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    scope: Option<&ExecutionScope>,
    model: &str,
    name: &str,
    file: &str,
) -> Result<(PathBuf, String), String> {
    let chat_id = session.lock().await.chat_id.clone();
    let roots = get_chat_skill_roots(app.clone(), scope, &chat_id).await;
    let pack = find_skill(&roots, name).await?;
    let id = &pack.full.index.name;
    if !is_lent(&pack.full.index.source) {
        return Err(format!(
            "`resource` reads files of MCP skills and of skills lent by the editor, and '{id}' is neither"
        ));
    }
    let is_active = {
        let live = session.lock().await;
        let mut active = live.active_skill_instances.iter();
        active.any(|skill| skill.lent && skill.pin.id == *id)
    };
    if !is_active {
        return Err(format!("Load '{id}' before reading its files"));
    }
    let skill = pack.path.parent().ok_or("The skill has no folder")?;
    let folder = skill.parent().ok_or("The skill has no folder")?;
    // `${CLAUDE_SKILL_DIR}` in the instructions became this folder.
    let link = Path::new(file).strip_prefix(skill).ok();
    let relative = skill
        .file_name()
        .and_then(|skill| {
            below(
                Path::new(skill),
                link.and_then(Path::to_str).unwrap_or(file),
            )
        })
        .ok_or_else(|| format!("'{file}' is not a path inside the editor's skills"))?;
    let path = folder.join(&relative);
    crate::files_in_workspace::check_file_privacy_for_model_context(app.gcx.clone(), &path).await?;
    crate::privacy::filename_filter::check_path(&app.gcx, model, &path)?;
    let read = refact_skills::read_linked_file(folder, &relative);
    let text = tokio::time::timeout(READ_TIME, read)
        .await
        .unwrap_or_else(|_| Err("the editor's folder does not answer".into()))
        .map_err(|reason| {
            format!("Cannot read '{file}' of '{id}': {reason}. Paths start at the skill's folder")
        })?;
    Ok((path, text))
}

/// Follows a link from the folder `skill`. It may lead to the skills next to it, but not out.
fn below(skill: &Path, file: &str) -> Option<PathBuf> {
    let file = file.split('#').next()?.trim();
    if file.is_empty() || file.starts_with('/') || file.contains(['\\', ':', '\0']) {
        return None;
    }
    let mut path = skill.to_path_buf();
    for part in file.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if !path.pop() {
                    return None;
                }
            }
            part => path.push(part),
        }
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::skill_activation::{activate, local_catalog, next_skill_update_with_facts};
    use crate::ext::skills_context::max_index_bytes;
    use crate::ext::skills::{resolve_skills, SkillRoots};
    use crate::python_tool::catalog_binding::catalog;
    use crate::wiring::integrations::chat_mcp_config_path;
    use refact_chat_api::SkillActivationOrigin;
    use refact_tool_api::{ToolSource, ToolSourceType};

    fn tool(name: &str, display_name: &str, config_path: &str) -> ToolDesc {
        ToolDesc {
            name: name.into(),
            display_name: display_name.into(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
            output_schema: None,
            annotations: None,
            experimental: false,
            allow_parallel: false,
            source: ToolSource {
                source_type: ToolSourceType::Integration,
                config_path: config_path.into(),
            },
        }
    }

    #[test]
    fn lent_tools_are_known_by_the_names_the_model_reads() {
        let lent = chat_mcp_config_path("lease", "idea");
        let descriptions = [
            tool("mcp_ide_idea_echo", "echo", &lent),
            tool("mcp_ide_idea_cat", "cat", &lent),
            tool("ide_idea_cat", "ide_idea_cat", "/config/cmdline_idea.yaml"),
            tool("mcp_docs_read", "read", "/config/mcp_docs.yaml"),
        ];
        let mut python = catalog(&descriptions, false, 10_000);
        let echo = LentTool {
            server: "idea".into(),
            name: "echo".into(),
            function: "mcp_ide_idea_echo".into(),
        };
        assert!(tools(&descriptions, &python).contains(&echo));

        bind_short_names(&mut python, &descriptions);
        let tool = |name: &str| Some(python.resolve(name)?.tool_name.as_str());
        assert_eq!(tool("ide_idea_echo"), Some("mcp_ide_idea_echo"));
        assert_eq!(tool("mcp_ide_idea_echo"), Some("mcp_ide_idea_echo"));
        assert_eq!(tool("ide_idea_cat"), Some("ide_idea_cat"));
        assert_eq!(tool("docs_read"), None);

        python
            .functions
            .retain(|f| f.tool_name != "mcp_ide_idea_echo");
        assert!(!tools(&descriptions, &python).contains(&echo));
    }

    #[test]
    fn the_guide_names_only_what_the_chat_can_call() {
        let echo = LentTool {
            server: "idea".into(),
            name: "echo".into(),
            function: "mcp_ide_idea_echo".into(),
        };
        let call = "`await mcp_ide_idea_echo(...)`";
        let read = "the native tool `activate_skill(name=\"ide:lint\", resource=";
        for (tools, can_load) in [(vec![echo], false), (vec![], true)] {
            let guide = guide("ide:lint", &tools, can_load);
            assert_eq!(guide.contains(call), !tools.is_empty(), "{guide}");
            assert_eq!(guide.contains(read), can_load, "{guide}");
            assert_eq!(guide.contains("activate_skill"), can_load, "{guide}");
        }
    }

    #[test]
    fn a_link_leads_to_the_skills_and_not_out() {
        let below = |file| below(Path::new("lint"), file);
        for (file, path) in [
            ("tools.md", "lint/tools.md"),
            ("./a//b.md#part", "lint/a/b.md"),
            ("a/../b.md", "lint/b.md"),
            ("../notebook/SKILL.md", "notebook/SKILL.md"),
        ] {
            assert_eq!(below(file), Some(path.into()), "{file}");
        }
        for file in [
            "",
            "#part",
            "../../x",
            "../lint/../../x",
            "/etc/hosts",
            "a\\..\\..\\x",
            "C:x",
            "https://example.com",
            "a\0",
        ] {
            assert_eq!(below(file), None, "{file}");
        }
    }

    fn write_skills(folder: &Path, count: usize) {
        for i in 0..count {
            let skill = folder.join(format!("skill-{i}"));
            std::fs::create_dir_all(&skill).unwrap();
            let text = format!("---\nname: skill-{i}\ndescription: x\n---\nDo {i}.");
            std::fs::write(skill.join("SKILL.md"), text).unwrap();
        }
    }

    #[tokio::test]
    async fn lent_skills_have_their_own_place_in_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let root =
            |folder: &str, source| SkillRoot::within(dir.path().join(folder), dir.path(), source);
        write_skills(&dir.path().join("own"), 100);
        write_skills(&dir.path().join("lent"), 40);
        let own = root("own", CommandSource::GlobalRefact);
        let lent = root("lent", CommandSource::LentByEditor(dir.path().into()));
        let (alone, _) = local_catalog(&resolve_skills(&SkillRoots(vec![own.clone()])).await);
        let both = SkillRoots(vec![lent, own]);
        let (list, facts) = local_catalog(&resolve_skills(&both).await);
        let added = list
            .strip_prefix(&alone)
            .expect("the rest of the list is the same");
        assert_eq!(added.matches("\n- **ide:skill-").count(), 32);
        let offered = facts.offered.iter().filter(|id| id.starts_with("ide:"));
        assert_eq!(offered.count(), 32);
        assert!(!facts.omitted.is_empty());
        let room = |list: &str| max_index_bytes(list) - list.len();
        assert_eq!(room(&list), room(&alone), "for the skills of MCP servers");
    }

    #[tokio::test]
    async fn a_request_repeats_no_update_until_something_changes() {
        let dir = tempfile::tempdir().unwrap();
        write_skills(dir.path(), 1);
        let source = CommandSource::LentByEditor(dir.path().into());
        let roots = SkillRoots(vec![SkillRoot::within(
            dir.path().into(),
            dir.path(),
            source,
        )]);
        let id = "ide:skill-0";
        let model = SkillActivationOrigin::Model;
        let active = [activate(&roots, id, model, "", "chat", None).await.unwrap()];
        let (index, facts) = local_catalog(&resolve_skills(&roots).await);
        let update = |messages: &[_], tools: &[LentTool]| {
            let (index, facts) = (Some(index.as_str()), facts.clone());
            next_skill_update_with_facts(messages, &active, index, &[], tools, true, facts)
        };
        let without = update(&[], &[]).unwrap();
        assert!(without
            .content
            .content_text_only()
            .contains("None of the editor's MCP tools can be called in this chat now."));
        let echo = [LentTool {
            server: "idea".into(),
            name: "echo".into(),
            function: "mcp_ide_idea_echo".into(),
        }];
        let with = update(&[without.clone()], &echo).unwrap();
        assert!(with
            .content
            .content_text_only()
            .contains("- `echo` of `idea`: `await mcp_ide_idea_echo(...)`"));
        assert!(update(&[without, with], &echo).is_none());
    }
}
