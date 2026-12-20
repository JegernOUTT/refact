use std::path::Path;

use refact_chat_api::ThreadParams;
use refact_python_catalog::{build_catalog, provider_native_tool_names, CatalogOptions, PythonCatalog};
use refact_tool_api::ToolDesc;

use crate::agents::tool_authority::{allows_dispatch, canonical};
use crate::subchat::ToolsPolicy;
use crate::tools::tools_list::is_mcp_tool;

pub struct EffectiveTools {
    pub native: Vec<String>,
    pub python: PythonCatalog,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct ToolInventory {
    pub native: Vec<String>,
    pub python: Vec<String>,
}

impl EffectiveTools {
    /// Native tools and the Python names discovery shows: the private host calls of the
    /// built-in namespaces are left out and the namespace roots (`browser`, ...) listed.
    pub fn inventory(&self) -> ToolInventory {
        ToolInventory {
            native: self.native.clone(),
            python: self.python.discoverable_names(),
        }
    }
}

pub fn is_mcp_proxy(name: &str) -> bool {
    matches!(name, "mcp_tool_search" | "mcp_call")
}

pub fn family_allows(thread: &ThreadParams, tool: &ToolDesc) -> bool {
    thread.allow_mcp_tools || !(is_mcp_proxy(&tool.name) || is_mcp_tool(tool))
}

pub fn python_only(thread: &ThreadParams, child: Option<&ToolsPolicy>) -> bool {
    crate::chat::companion::is_companion(thread) || matches!(child, Some(ToolsPolicy::None))
}

pub fn llm_allowed(thread: &ThreadParams, child: Option<&ToolsPolicy>) -> bool {
    !python_only(thread, child) && !crate::chat::companion::is_buddy_background_run(thread)
}

/// Whether the built-in `desktop` and `feeds` namespaces may be offered: an ordinary chat whose
/// tools are not restricted, as for `engine()`: no command allowance, no child ceiling other
/// than all tools, not Python-only and not a background Buddy run. `browser` instead follows
/// the offered `chrome` function.
pub fn facades_allowed(
    thread: &ThreadParams,
    commands: &[String],
    child: Option<&ToolsPolicy>,
) -> bool {
    llm_allowed(thread, child)
        && commands.is_empty()
        && child.is_none_or(|policy| matches!(policy, ToolsPolicy::All))
}

/// Build both inventories from the already scoped mode catalog and pinned turn authority.
pub fn effective_tools(
    thread: &ThreadParams,
    descriptions: &[ToolDesc],
    mcp_lazy: bool,
    (commands, child): &(Vec<String>, Option<ToolsPolicy>),
    mut options: BindOptions,
) -> EffectiveTools {
    options.llm &= !crate::chat::companion::is_buddy_background_run(thread);
    options.engine &= commands.is_empty()
        && child
            .as_ref()
            .is_none_or(|policy| matches!(policy, ToolsPolicy::All));
    let authorized = |tool: &ToolDesc| {
        family_allows(thread, tool)
            && (commands.is_empty()
                || commands
                    .iter()
                    .any(|allowed| canonical(allowed) == canonical(&tool.name)))
            && child
                .as_ref()
                .is_none_or(|policy| allows_dispatch(policy, &tool.name))
    };
    let has = |name: &str| {
        descriptions
            .iter()
            .any(|tool| tool.name == name && authorized(tool))
    };
    if python_only(thread, child.as_ref()) {
        let mut python = catalog_with_options(
            &[],
            false,
            BindOptions {
                llm: false,
                engine: false,
                ..options
            },
        );
        python.helpers.retain(|function| {
            matches!(
                function.py_name.as_str(),
                "help"
                    | "tools"
                    | refact_python_catalog::AVAILABLE_TOOLS_HELPER
                    | refact_python_catalog::SHOW_HELPER
            )
        });
        let native = vec![refact_python_catalog::PYTHON_TOOL_NAME.to_owned()];
        return EffectiveTools {
            native,
            python,
        };
    }
    let native = provider_native_tool_names()
        .filter(|name| *name == refact_python_catalog::PYTHON_TOOL_NAME || has(name))
        .map(str::to_owned)
        .collect();
    let mut python = catalog_with_options(descriptions, mcp_lazy, options);
    python.functions.retain(|function| has(&function.tool_name));
    python
        .helpers
        .retain(|function| match function.tool_name.as_str() {
            "mcp_search" => has("mcp_tool_search"),
            "mcp_call" => has("mcp_call"),
            refact_python_catalog::RUN_HELPER => has(refact_python_catalog::RUN_TOOL),
            _ => true,
        });
    python.bind_facade_helpers(facades_allowed(thread, commands, child.as_ref()));
    EffectiveTools {
        native,
        python,
    }
}

pub const INTRO: &str = "Run Python 3 (Monty subset), including top-level await, to compose tools. The last expression is returned. Nested tools return ToolResult dictionaries (ok, data, text, files, diffs, images, error, truncated). Use result['ok'] and result['text'], not result.ok or result.text. Await async tools with named arguments; do not await synchronous helpers like read and grep. PermissionError means a call was denied; TypeError means invalid arguments. Scripts can write to ARTIFACTS_DIR; other direct file changes require an auto-approved equivalent editing tool. Call the editing tool if approval is needed. Variables persist per chat; restart clears variables, not files. If Python is stuck, call with action: hard_restart instead of code. Recovery requires approval and keeps files. A long run continues in the background; its result arrives in this chat by itself and starts your next turn. Do not poll or start another Python run while it is active.\n\n";

#[cfg(test)]
pub(crate) const CODE_MODE_INTRO: &str = "Code mode is active. Call tool functions from this python tool; discover them with tools() and help(name).\n\n";

#[cfg(test)]
pub(crate) fn describe_code_mode(tool: &mut ToolDesc) {
    tool.description = format!(
        "{CODE_MODE_INTRO}{}",
        tool.description.replace(
            "take keyword arguments: the same arguments as the direct tool of the same name.",
            "take the keyword arguments listed below.",
        )
    );
}

#[cfg(test)]
#[test]
fn code_mode_rewrites_the_real_catalog_direct_call_sentence() {
    use crate::tools::tools_description::Tool;
    let tool = crate::tools::tool_python::ToolPython::default();
    let mut description = tool.tool_description();
    let mut cat = description.clone();
    cat.name = "cat".into();
    description.description = format!("{INTRO}{}", catalog(&[cat], false, 50_000).description);
    let original =
        "take keyword arguments: the same arguments as the direct tool of the same name.";
    assert!(description.description.contains(original));
    describe_code_mode(&mut description);
    assert!(!description.description.contains(original));
    assert!(description
        .description
        .contains("take the keyword arguments listed below."));
}

#[cfg(test)]
mod facade_binding_tests {
    use super::*;
    use crate::tools::tools_description::Tool;

    #[test]
    fn namespaces_need_chrome_or_an_unrestricted_chat() {
        let mut chrome = crate::tools::tool_python::ToolPython::default().tool_description();
        chrome.name = "chrome".into();
        let mut cat = chrome.clone();
        cat.name = "cat".into();
        let descriptions = vec![chrome, cat];
        let options = BindOptions {
            max_chars: 10_000,
            llm: false,
            engine: false,
        };
        let roots = |thread: &ThreadParams, authority: (Vec<String>, Option<ToolsPolicy>)| {
            let python = effective_tools(thread, &descriptions, false, &authority, options)
                .inventory()
                .python;
            assert!(
                !python
                    .iter()
                    .any(|name| refact_python_catalog::is_facade_helper(name)),
                "{python:?}"
            );
            refact_python_catalog::FACADE_ROOTS
                .iter()
                .copied()
                .filter(|root| python.iter().any(|name| name == root))
                .collect::<Vec<_>>()
        };
        let ordinary = ThreadParams::default();
        let all = ["browser", "desktop", "feeds"];
        assert_eq!(roots(&ordinary, (vec![], None)), all);
        assert_eq!(roots(&ordinary, (vec![], Some(ToolsPolicy::All))), all);
        assert_eq!(roots(&ordinary, (vec!["chrome".into()], None)), ["browser"]);
        assert!(roots(&ordinary, (vec!["cat".into()], None)).is_empty());
        assert_eq!(
            roots(
                &ordinary,
                (vec![], Some(ToolsPolicy::Only(vec!["chrome".into()])))
            ),
            ["browser"]
        );
        assert!(roots(&ordinary, (vec![], Some(ToolsPolicy::None))).is_empty());
        assert_eq!(
            &refact_python_kernel::kernel::FACADE_ROOTS[..],
            refact_python_catalog::FACADE_ROOTS,
            "the kernel loads the namespaces discovery lists"
        );
        assert!(facades_allowed(&ordinary, &[], None));
        assert!(!facades_allowed(&ordinary, &["cat".into()], None));
        assert!(!facades_allowed(&ordinary, &[], Some(&ToolsPolicy::None)));
    }
}

pub fn catalog(tools: &[ToolDesc], mcp_lazy: bool, max_chars: usize) -> PythonCatalog {
    catalog_with_llm(tools, mcp_lazy, max_chars, false)
}
pub fn catalog_with_llm(
    tools: &[ToolDesc],
    mcp_lazy: bool,
    max_chars: usize,
    llm: bool,
) -> PythonCatalog {
    catalog_with_options(
        tools,
        mcp_lazy,
        BindOptions {
            max_chars,
            llm,
            engine: false,
        },
    )
}
/// `options.engine` binds and describes `engine()` with the registered engine functions.
pub fn catalog_with_options(
    tools: &[ToolDesc],
    mcp_lazy: bool,
    options: BindOptions,
) -> PythonCatalog {
    build_catalog(
        tools,
        &CatalogOptions {
            mcp_lazy,
            max_chars: options.max_chars,
            llm: options.llm,
            // Without the Python tool runtime (core's own tests) there are no engine functions.
            engine: if options.engine {
                crate::wiring::python::hooks()
                    .map(|runtime| runtime.engine_docs())
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
        },
    )
}
/// Catalog options that depend on project settings.
#[derive(Clone, Copy, Debug)]
pub struct BindOptions {
    pub max_chars: usize,
    pub llm: bool,
    /// `python_engine_read_enabled`: bind and describe `engine()`.
    pub engine: bool,
}
impl BindOptions {
    pub fn from_settings(settings: &refact_work_core::CoordinationSettings) -> Self {
        Self {
            max_chars: settings.python_max_catalog_chars,
            llm: settings.python_max_llm_calls > 0,
            engine: settings.python_engine_read_enabled,
        }
    }
    /// Bind catalog switches to an explicit chat-bound project root. `None` is global settings;
    /// unlike `for_project`, this never follows the currently active workspace.
    pub async fn for_bound_project(project_root: Option<&Path>) -> Self {
        let settings = match project_root {
            Some(root) => crate::runtime_settings::coordination_for_project(root)
                .await
                .ok(),
            None => None,
        }
        .unwrap_or_else(refact_work_core::coordination_settings);
        Self::from_settings(&settings)
    }
    pub async fn for_project(gcx: crate::global_context::SharedGlobalContext) -> Self {
        let settings = match crate::files_correction::get_active_project_path(gcx).await {
            Some(root) => crate::runtime_settings::coordination_for_project(&root)
                .await
                .ok(),
            None => None,
        }
        .unwrap_or_else(refact_work_core::coordination_settings);
        Self::from_settings(&settings)
    }
    /// A run binds the helpers the tool description advertises (built by `for_project`),
    /// even when its scope root has other settings; budgets and switches stay the run's own.
    pub async fn for_run(
        gcx: crate::global_context::SharedGlobalContext,
        settings: &refact_work_core::CoordinationSettings,
    ) -> Self {
        let described = Self::for_project(gcx).await;
        Self {
            llm: described.llm,
            engine: described.engine,
            ..Self::from_settings(settings)
        }
    }
}
pub fn bind(
    tools: &mut Vec<Box<dyn crate::tools::tools_description::Tool + Send>>,
    lazy: bool,
    options: BindOptions,
) {
    let descriptions: Vec<_> = tools.iter().map(|t| t.tool_description()).collect();
    let recovery = if options.engine {
        "For configuration recovery, call await engine(\"recovery.status\") and await engine(\"recovery.validate\"). A refresh only schedules work; use recovery.observe in a later call. Never replay ambiguous delivery.\n\n"
    } else {
        ""
    };
    let description = format!(
        "{INTRO}{recovery}{}",
        catalog_with_options(&descriptions, lazy, options).description
    );
    for tool in tools.iter_mut() {
        if tool.tool_description().name == "python" {
            *tool = Box::new(crate::tools::tool_python::ToolPython {
                description: description.clone(),
            });
        }
    }
}
