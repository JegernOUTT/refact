//! Compile-time inventory of first-party capability guides and workflows.
//!
//! Built-in IDs have three components (`builtin:<kind>:<asset>`), so they cannot
//! collide with local `name` or installed `plugin:name` invocation IDs. This
//! inventory is independent of on-disk discovery. The shared resolver exposes
//! its metadata and loads individual packs without granting any permissions.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinSkillProvenance {
    /// The asset is checked into Refact and compiled into this binary.
    FirstParty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinSkillKind {
    Capability,
    Workflow {
        /// Exact shipped mode ID, which may contain underscores.
        mode_id: &'static str,
        /// Mapping for a consumer to consider, not an activation instruction.
        startup_candidate: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinSkillIndex {
    pub slug: &'static str,
    pub id: &'static str,
    pub description: &'static str,
    pub kind: BuiltinSkillKind,
    pub provenance: BuiltinSkillProvenance,
}

/// List compact metadata without opening or parsing skill bodies at runtime.
pub fn index() -> &'static [BuiltinSkillIndex] {
    INDEX
}

/// Look up metadata without loading a body.
pub fn get(id: &str) -> Option<&'static BuiltinSkillIndex> {
    INDEX.iter().find(|entry| entry.id == id)
}

/// Load the exact SKILL.md, only for a known, case-sensitive reserved ID.
pub fn load_pack(id: &str) -> Option<&'static str> {
    INDEX
        .iter()
        .position(|entry| entry.id == id)
        .map(|i| PACKS[i])
}

/// Resolve only explicitly embedded companion paths for the owning pack.
/// Never interpret a built-in link as a path on the host filesystem.
pub fn load_reference(id: &str, path: &str) -> Option<&'static str> {
    if let Some((_, references)) = WORKFLOW_REFERENCES.iter().find(|(key, _)| *key == id) {
        return match path {
            "references/prompt.md" => Some(references.prompt),
            "references/plan-template.md" => references.plan_template,
            _ => None,
        };
    }
    match (id, path) {
        ("builtin:capability:refact-python-code-mode", "references/results.md") => Some(
            include_str!("../builtin/capabilities/refact-python-code-mode/references/results.md"),
        ),
        _ => None,
    }
}

/// Text only. Shipped mode policy and the YAML override schema live elsewhere.
#[derive(Clone, Copy)]
pub struct WorkflowInstructions {
    pub prompt: &'static str,
    pub plan_template: Option<&'static str>,
}

/// Look up trusted text by the shipped default filename, not by a user skill name.
pub fn workflow_instructions(mode_id: &str) -> Option<WorkflowInstructions> {
    let entry = INDEX.iter().find(|entry| {
        matches!(entry.kind, BuiltinSkillKind::Workflow { mode_id: id, .. } if id == mode_id)
    })?;
    WORKFLOW_REFERENCES
        .iter()
        .find_map(|(id, refs)| (*id == entry.id).then_some(*refs))
}

/// Load the exact Markdown after frontmatter, by reserved ID only.
pub fn load_body(id: &str) -> Option<&'static str> {
    INDEX
        .iter()
        .position(|entry| entry.id == id)
        .map(|i| BODIES[i])
}

/// Look up a declared startup candidate by exact shipped mode ID.
/// This function does not activate the skill.
pub fn startup_skill_id(mode_id: &str) -> Option<&'static str> {
    INDEX.iter().find_map(|entry| match entry.kind {
        BuiltinSkillKind::Workflow {
            mode_id: mode,
            startup_candidate: true,
        } if mode == mode_id => Some(entry.id),
        _ => None,
    })
}

// Built-in assets intentionally use a fixed, plain frontmatter layout. Split
// it at compile time, not with a runtime YAML parser or duplicated descriptions.
// The integration test checks this narrow layout against real YAML semantics.
const fn asset_parts(asset: &'static str, slug: &str) -> (&'static str, &'static str) {
    let (opening, rest) = line(asset);
    let (name, rest) = line(rest);
    let (desc, rest) = line(rest);
    let (invocable, rest) = line(rest);
    let (closing, body) = line(rest);
    assert!(
        bytes_equal(opening.as_bytes(), b"---"),
        "invalid built-in opening delimiter"
    );
    assert!(
        bytes_equal(closing.as_bytes(), b"---"),
        "invalid built-in closing delimiter"
    );
    assert!(
        bytes_equal(strip_prefix(name, "name: ").as_bytes(), slug.as_bytes()),
        "built-in name must match asset slug"
    );
    assert!(
        bytes_equal(invocable.as_bytes(), b"user-invocable: false"),
        "built-in asset must be internal"
    );
    let description = strip_prefix(desc, "description: ").trim_ascii();
    assert!(
        !description.is_empty(),
        "built-in description must not be empty"
    );
    assert!(
        !body.trim_ascii().is_empty(),
        "built-in body must not be empty"
    );
    (description, body)
}

const fn line(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end = if i > 0 && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            return (text.split_at(end).0, text.split_at(i + 1).1);
        }
        i += 1;
    }
    panic!("missing built-in frontmatter line");
}

const fn strip_prefix<'a>(text: &'a str, prefix: &str) -> &'a str {
    let (head, rest) = text.split_at(prefix.len());
    assert!(
        bytes_equal(head.as_bytes(), prefix.as_bytes()),
        "invalid built-in frontmatter field"
    );
    rest
}

const fn bytes_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

// Generate the parallel arrays from a single declaration, so the position of
// each compact entry also selects its body. Paths can never come from callers.
macro_rules! inventory {
    (
        capabilities { $($cap:literal),* $(,)? }
        workflows { $($mode:literal => ($flow:literal, $startup:literal $(, $template:literal)?)),* $(,)? }
    ) => {
        const INDEX: &[BuiltinSkillIndex] = &[
            $(BuiltinSkillIndex {
                slug: $cap,
                id: concat!("builtin:capability:", $cap),
                description: asset!("capabilities", $cap).0,
                kind: BuiltinSkillKind::Capability,
                provenance: BuiltinSkillProvenance::FirstParty,
            },)*
            $(BuiltinSkillIndex {
                slug: $flow,
                id: concat!("builtin:workflow:", $flow),
                description: asset!("workflows", $flow).0,
                kind: BuiltinSkillKind::Workflow { mode_id: $mode, startup_candidate: $startup },
                provenance: BuiltinSkillProvenance::FirstParty,
            },)*
        ];
        const PACKS: &[&str] = &[
            $(include_str!(concat!("../builtin/capabilities/", $cap, "/SKILL.md")),)*
            $(include_str!(concat!("../builtin/workflows/", $flow, "/SKILL.md")),)*
        ];
        const BODIES: &[&str] = &[
            $(asset!("capabilities", $cap).1,)*
            $(asset!("workflows", $flow).1,)*
        ];
        const WORKFLOW_REFERENCES: &[(&str, WorkflowInstructions)] = &[
            $((concat!("builtin:workflow:", $flow), WorkflowInstructions {
                prompt: include_str!(concat!("../builtin/workflows/", $flow, "/references/prompt.md")),
                plan_template: plan_template!($flow $(, $template)?),
            }),)*
        ];
    };
}

macro_rules! plan_template {
    ($flow:literal) => {
        None
    };
    ($flow:literal, $template:literal) => {
        Some(include_str!(concat!(
            "../builtin/workflows/",
            $flow,
            "/references/",
            $template
        )))
    };
}

macro_rules! asset {
    ($group:literal, $slug:literal) => {
        asset_parts(
            include_str!(concat!("../builtin/", $group, "/", $slug, "/SKILL.md")),
            $slug,
        )
    };
}

inventory! {
    capabilities {
        "refact-agents",
        "refact-apps",
        "refact-artifacts",
        "refact-browser-visual-qa",
        "refact-buddy",
        "refact-code-navigation",
        "refact-codegraph-review",
        "refact-computer-use",
        "refact-context-recovery",
        "refact-engine-operations",
        "refact-git",
        "refact-goals",
        "refact-integrations-models",
        "refact-knowledge-history",
        "refact-mcp",
        "refact-presentation",
        "refact-python-code-mode",
        "refact-review",
        "refact-scheduling",
        "refact-shell-processes",
        "refact-skill-authoring",
        "refact-task-board",
        "refact-web-search",
        "refact-workspace-files",
        "refact-worktrees",
    }
    workflows {
        "agent" => ("refact-workflow-agent", false, "plan-template.md"),
        "ask" => ("refact-workflow-ask", false),
        "brainstorming" => ("refact-workflow-brainstorming", false),
        "buddy" => ("refact-workflow-buddy", false),
        "configurator" => ("refact-workflow-configurator", false),
        "debug" => ("refact-workflow-debug", false),
        "design" => ("refact-workflow-design", false),
        "explore" => ("refact-workflow-explore", false),
        "learn" => ("refact-workflow-learn", false),
        "past_work" => ("refact-workflow-past-work", false),
        "plan" => ("refact-workflow-plan", false),
        "review" => ("refact-workflow-review", true),
        "setup" => ("refact-workflow-setup", false),
        "setup_agents_md" => ("refact-workflow-setup-agents-md", false),
        "setup_commands" => ("refact-workflow-setup-commands", false),
        "setup_hooks" => ("refact-workflow-setup-hooks", false),
        "setup_knowledge" => ("refact-workflow-setup-knowledge", false),
        "setup_mcp" => ("refact-workflow-setup-mcp", false),
        "setup_modes" => ("refact-workflow-setup-modes", false),
        "setup_skills" => ("refact-workflow-setup-skills", false),
        "setup_subagents" => ("refact-workflow-setup-subagents", false),
        "shell" => ("refact-workflow-shell", false),
        "solo" => ("refact-workflow-solo", false, "plan-template.md"),
        "task_agent" => ("refact-workflow-task-agent", false, "plan-template.md"),
        "task_planner" => ("refact-workflow-task-planner", true, "plan-template.md"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_references_preserve_yaml_line_endings() {
        for (id, references) in WORKFLOW_REFERENCES {
            for body in std::iter::once(references.prompt).chain(references.plan_template) {
                assert!(
                    !body.contains('\r'),
                    "{id}: workflow references must use LF"
                );
            }
        }
    }
}
