//! The builtin tool catalog this crate's tests run with. The builtin factory lives in
//! `refact-tools`, above this crate, so the tests install core's descriptor mirror of it
//! (`refact_lsp::wiring::tools::core_test_tools`) with this crate's own tools made real again,
//! which is the catalog these tests had while they lived in core.

use refact_lsp::tools::tools_description::{Tool, ToolGroup};
use refact_lsp::wiring::tools::core_test_tools::CoreTestTools;
use refact_lsp::wiring::tools::BuiltinToolProvider;

use crate::tools::tool_app::{family_for_tool, ToolApp};
use crate::tools::tool_review::{ReviewToolKind, ToolReview};
use crate::tools::tool_schedule::ToolSchedule;

pub(crate) struct FeaturesTestTools;

/// This crate's tool for a descriptor the mirror reports, or the descriptor itself.
fn real(tool: Box<dyn Tool + Send>, config_path: &str) -> Box<dyn Tool + Send> {
    let name = tool.tool_description().name;
    if name == "schedule" {
        return Box::new(ToolSchedule::new(config_path.to_string()));
    }
    if let Some(tool) = ReviewToolKind::ALL
        .into_iter()
        .map(ToolReview)
        .find(|tool| tool.name() == name)
    {
        return Box::new(tool);
    }
    if let Some(family) = family_for_tool(&name) {
        return Box::new(ToolApp {
            config_path: config_path.to_string(),
            family,
        });
    }
    tool
}

impl BuiltinToolProvider for FeaturesTestTools {
    fn system_tools(&self, config_path: String) -> Vec<Box<dyn Tool + Send>> {
        CoreTestTools
            .system_tools(config_path.clone())
            .into_iter()
            .map(|tool| real(tool, &config_path))
            .collect()
    }

    fn builtin_tool_groups(&self, config_path: String) -> Vec<ToolGroup> {
        let mut groups = CoreTestTools.builtin_tool_groups(config_path.clone());
        for group in &mut groups {
            group.tools = std::mem::take(&mut group.tools)
                .into_iter()
                .map(|tool| real(tool, &config_path))
                .collect();
        }
        groups
    }
}

pub(crate) fn install() {
    refact_lsp::wiring::tools::install(&FeaturesTestTools);
}

#[test]
fn the_test_catalog_has_this_crates_real_tools() {
    let names = |tools: &[Box<dyn Tool + Send>]| -> Vec<String> {
        tools
            .iter()
            .map(|tool| tool.tool_description().name)
            .collect()
    };
    let groups = FeaturesTestTools.builtin_tool_groups(String::new());
    let mirror = CoreTestTools.builtin_tool_groups(String::new());
    assert_eq!(groups.len(), mirror.len());
    for (group, mirrored) in groups.iter().zip(&mirror) {
        assert_eq!(group.name, mirrored.name);
        assert_eq!(names(&group.tools), names(&mirrored.tools));
    }
    let system = FeaturesTestTools.system_tools(String::new());
    assert!(names(&system).iter().any(|name| name == "schedule"));
}
