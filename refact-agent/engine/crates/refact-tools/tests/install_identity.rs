//! A second builtin tool provider of a different type must not replace or silently join the
//! installed one. The provider lives in a process-wide `OnceLock`, so this check has a process of
//! its own.

use refact_lsp::tools::tools_description::{Tool, ToolGroup, ToolGroupCategory};
use refact_lsp::wiring::tools::{install, provider, BuiltinToolProvider};

/// Two zero-sized providers, like the real one: an address comparison cannot tell them apart.
struct First;
struct Second;

fn groups(name: &str) -> Vec<ToolGroup> {
    vec![ToolGroup {
        name: name.into(),
        description: String::new(),
        category: ToolGroupCategory::Builtin,
        tools: Vec::new(),
    }]
}

impl BuiltinToolProvider for First {
    fn system_tools(&self, _config_path: String) -> Vec<Box<dyn Tool + Send>> {
        Vec::new()
    }

    fn builtin_tool_groups(&self, _config_path: String) -> Vec<ToolGroup> {
        groups("first")
    }
}

impl BuiltinToolProvider for Second {
    fn system_tools(&self, _config_path: String) -> Vec<Box<dyn Tool + Send>> {
        Vec::new()
    }

    fn builtin_tool_groups(&self, _config_path: String) -> Vec<ToolGroup> {
        groups("second")
    }
}

static FIRST: First = First;

fn refusal(install: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let refused =
        std::panic::catch_unwind(install).expect_err("a provider of another type must be refused");
    refused
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn installing_a_provider_of_another_type_panics_and_keeps_the_first() {
    install(&FIRST);
    install(&FIRST);
    assert!(refact_lsp::wiring::tools::require_installed().is_ok());

    // `Second` at the very address of `FIRST`: only the type tells them apart.
    // SAFETY: both types are zero-sized with alignment 1, so any non-null pointer is a valid
    // reference to either; nothing is read through it.
    let second: &'static Second = unsafe { &*std::ptr::addr_of!(FIRST).cast::<Second>() };
    assert!(std::ptr::addr_eq(&FIRST, second));
    let message = refusal(|| install(second));
    assert!(
        message.contains("different builtin tool provider"),
        "{message}"
    );
    assert!(message.contains("Second"), "{message}");

    // The real provider is another type as well.
    let message = refusal(refact_tools::install);
    assert!(message.contains("BuiltinTools"), "{message}");

    // The first provider stays installed.
    let installed = provider().unwrap().builtin_tool_groups(String::new());
    let names: Vec<&str> = installed.iter().map(|group| group.name.as_str()).collect();
    assert_eq!(names, ["first"]);
}
