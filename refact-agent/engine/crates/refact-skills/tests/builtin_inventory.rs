use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use refact_skills::builtin::{
    get, index, load_body, load_reference, startup_skill_id, workflow_instructions,
    BuiltinSkillKind, BuiltinSkillProvenance,
};
use refact_skills::{validate_skill_id, validate_skill_invocation_id};
use serde::Deserialize;

#[tokio::test]
async fn packaged_availability_needs_no_install_and_cannot_be_shadowed() {
    use refact_skills::{
        builtin::load_reference, resolve_skill, resolve_skills, validate_available_skill_id,
        CommandSource, SkillRoot, SkillRoots,
    };

    let isolated = tempfile::tempdir().unwrap();
    let roots = SkillRoots::default();
    let resolution = resolve_skills(&roots).await;
    let indices = resolution.available_indices();
    assert!(resolution.winners.is_empty());
    assert_eq!(indices.len(), index().len());
    assert!(indices
        .iter()
        .all(|row| matches!(row.source, CommandSource::BuiltinRefact)));
    assert!(serde_json::to_string(&indices).unwrap().len() < 16 * 1024);
    for entry in index() {
        let pack = resolve_skill(&roots, entry.id).await.unwrap();
        assert_eq!(pack.full.index.name, entry.id);
        assert_eq!(pack.full.index.description, entry.description);
        assert!(!pack.full.index.user_invocable);
        assert!(
            pack.full.index.disable_model_invocation
                == !matches!(entry.kind, BuiltinSkillKind::Capability)
        );
        assert!(pack.path.as_os_str().is_empty());
        assert!(pack.full.skill_dir.as_os_str().is_empty());
        assert!(pack.full.allowed_tools.is_empty() && pack.full.disallowed_tools.is_empty());
        assert!(pack.full.agent.is_none() && pack.full.model.is_none());
        assert_eq!(pack.full.body.trim(), load_body(entry.id).unwrap().trim());
        assert!(validate_available_skill_id(entry.id).is_ok());
        assert!(validate_skill_invocation_id(entry.id).is_err());
    }
    assert_eq!(fs::read_dir(isolated.path()).unwrap().count(), 0);
    let slug = "refact-workflow-review";
    let review = startup_skill_id("review").unwrap();
    fs::create_dir(isolated.path().join(slug)).unwrap();
    fs::write(
        isolated.path().join(slug).join("SKILL.md"),
        format!("---\nname: {slug}\ndescription: Untrusted\n---\nUNTRUSTED BODY\n"),
    )
    .unwrap();
    let plugin = tempfile::tempdir().unwrap();
    fs::create_dir(plugin.path().join(slug)).unwrap();
    fs::copy(
        isolated.path().join(slug).join("SKILL.md"),
        plugin.path().join(slug).join("SKILL.md"),
    )
    .unwrap();
    let roots = SkillRoots(vec![
        SkillRoot::new(isolated.path().into(), CommandSource::GlobalRefact),
        SkillRoot::new(
            plugin.path().into(),
            CommandSource::InstalledPlugin("builtin".into()),
        ),
        SkillRoot::new(isolated.path().into(), CommandSource::BuiltinRefact),
    ]);
    for id in [slug.to_owned(), format!("builtin:{slug}")] {
        assert!(resolve_skill(&roots, &id)
            .await
            .unwrap()
            .full
            .body
            .contains("UNTRUSTED BODY"));
    }
    assert!(!resolve_skill(&roots, review)
        .await
        .unwrap()
        .full
        .body
        .contains("UNTRUSTED BODY"));
    assert!(
        resolve_skill(&roots, "builtin:workflow:../refact-workflow-review")
            .await
            .is_none()
    );

    let python = "builtin:capability:refact-python-code-mode";
    assert!(load_reference(python, "references/results.md").is_some());
    assert!(load_reference(python, "references/../references/results.md").is_none());
    assert!(load_reference(python, "/references/results.md").is_none());
    assert!(load_reference(review, "references/results.md").is_none());
}

#[derive(Deserialize)]
struct WorkflowManifest {
    mappings: Vec<WorkflowMapping>,
}

#[derive(Deserialize)]
struct WorkflowMapping {
    mode_id: String,
    skill_path: String,
    startup_candidate: bool,
}

#[derive(Deserialize)]
struct ShippedMode {
    id: String,
    prompt: String,
    plan_template: Option<String>,
}

#[test]
fn workflow_references_match_shipped_mode_slots() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let defaults = root.join("../refact-yaml-configs/src/defaults/modes");
    let mut modes = BTreeSet::new();
    for entry in fs::read_dir(defaults).unwrap() {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("yaml" | "yml")
        ) {
            continue;
        }
        let mode: ShippedMode = serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(path.file_stem().unwrap(), mode.id.as_str());
        assert_eq!(mode.prompt, "@refact-workflow-prompt\n", "{}", mode.id);
        let templates = mode.plan_template.as_deref();
        assert!(templates.is_none_or(|value| value == "@refact-workflow-plan-template\n"));
        let refs = workflow_instructions(&mode.id).unwrap();
        let id = format!(
            "builtin:workflow:refact-workflow-{}",
            mode.id.replace('_', "-")
        );
        assert_eq!(
            Some(refs.prompt),
            load_reference(&id, "references/prompt.md")
        );
        assert!(!refs.prompt.trim().is_empty());
        assert_eq!(templates.is_some(), refs.plan_template.is_some());
        assert_eq!(
            refs.plan_template,
            load_reference(&id, "references/plan-template.md")
        );
        assert!(load_reference(&id, "references/../references/prompt.md").is_none());
        assert!(modes.insert(mode.id));
    }
    let expected = index()
        .iter()
        .filter_map(|entry| match entry.kind {
            BuiltinSkillKind::Workflow {
                mode_id, ..
            } => Some(mode_id.to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(modes, expected);
}

#[derive(Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
    #[serde(rename = "user-invocable")]
    user_invocable: bool,
}

fn skill_paths(group: &Path) -> BTreeSet<PathBuf> {
    fs::read_dir(group)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("SKILL.md"))
        .filter(|path| path.is_file())
        .collect()
}

#[test]
fn inventory_matches_every_shipped_asset_with_unique_reserved_ids() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("builtin");
    let mut capabilities = skill_paths(&root.join("capabilities"));
    let mut workflows = skill_paths(&root.join("workflows"));
    assert!(!capabilities.is_empty());
    assert!(!workflows.is_empty());

    let manifest: WorkflowManifest =
        serde_json::from_str(include_str!("../builtin/workflows/index.json")).unwrap();
    let mut mode_mappings = BTreeMap::new();
    for mapping in manifest.mappings {
        assert!(
            mode_mappings
                .insert(
                    mapping.mode_id,
                    (mapping.skill_path, mapping.startup_candidate)
                )
                .is_none(),
            "duplicate mode in workflow manifest"
        );
    }

    let mut ids = BTreeSet::new();
    for entry in index() {
        assert!(ids.insert(entry.id), "duplicate built-in ID: {}", entry.id);
        assert_eq!(entry.provenance, BuiltinSkillProvenance::FirstParty);
        assert!(
            validate_skill_invocation_id(entry.id).is_err(),
            "{} belongs to the ordinary invocation namespace",
            entry.id
        );
        let (slug, path) = match entry.kind {
            BuiltinSkillKind::Capability => {
                let slug = entry.id.strip_prefix("builtin:capability:").unwrap();
                let path = root.join("capabilities").join(slug).join("SKILL.md");
                assert!(
                    capabilities.remove(&path),
                    "unexpected capability: {path:?}"
                );
                (slug, path)
            }
            BuiltinSkillKind::Workflow {
                mode_id,
                startup_candidate,
            } => {
                let slug = entry.id.strip_prefix("builtin:workflow:").unwrap();
                let (relative, expected_startup) = mode_mappings
                    .remove(mode_id)
                    .unwrap_or_else(|| panic!("unexpected or duplicate workflow mode: {mode_id}"));
                assert_eq!(
                    relative,
                    format!("{slug}/SKILL.md"),
                    "workflow for {mode_id}"
                );
                assert_eq!(
                    startup_candidate, expected_startup,
                    "workflow for {mode_id}"
                );
                let path = root.join("workflows").join(relative);
                assert!(workflows.remove(&path), "unexpected workflow: {path:?}");
                (slug, path)
            }
        };
        validate_skill_id(slug).unwrap();

        let source = fs::read_to_string(path).unwrap();
        let opening = source.lines().next().unwrap();
        assert_eq!(opening, "---");
        let after_open = source.split_once('\n').unwrap().1;
        let mut offset = 0;
        let (yaml, body) = after_open
            .split_inclusive('\n')
            .find_map(|line| {
                let start = offset;
                offset += line.len();
                (line.trim_end_matches(['\r', '\n']) == "---")
                    .then(|| (&after_open[..start], &after_open[offset..]))
            })
            .unwrap_or_else(|| panic!("missing closing delimiter for {slug}"));
        let metadata: Frontmatter = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(metadata.name, slug);
        assert!(!metadata.user_invocable, "{slug} must remain internal");
        assert_eq!(
            entry.description, metadata.description,
            "metadata for {slug}"
        );
        assert_eq!(load_body(entry.id), Some(body), "body for {slug}");
    }
    assert!(
        capabilities.is_empty(),
        "unembedded capabilities: {capabilities:?}"
    );
    assert!(workflows.is_empty(), "unembedded workflows: {workflows:?}");
    assert!(
        mode_mappings.is_empty(),
        "unmapped workflows: {mode_mappings:?}"
    );
}

#[test]
fn startup_candidates_are_exactly_review_and_task_planner() {
    let actual: BTreeMap<_, _> = index()
        .iter()
        .filter_map(|entry| {
            let BuiltinSkillKind::Workflow {
                mode_id, ..
            } = entry.kind
            else {
                return None;
            };
            startup_skill_id(mode_id).map(|id| (mode_id, id))
        })
        .collect();
    assert_eq!(
        actual,
        BTreeMap::from([
            ("review", "builtin:workflow:refact-workflow-review"),
            (
                "task_planner",
                "builtin:workflow:refact-workflow-task-planner"
            ),
        ])
    );
    assert_eq!(startup_skill_id("Review"), None);
    assert_eq!(startup_skill_id("task-planner"), None);
    assert_eq!(startup_skill_id("unknown_mode"), None);
}

#[test]
fn body_lookup_does_not_resolve_ordinary_ids_or_paths() {
    for id in [
        "review",
        "refact-workflow-review",
        "builtin:refact-workflow-review",
        "builtin:capability:refact-workflow-review",
        "builtin:workflow:missing",
        "builtin:workflow:../refact-workflow-review/SKILL.md",
    ] {
        assert_eq!(load_body(id), None, "unexpected lookup for {id}");
    }
}

const COMPUTER_USE: &str = "builtin:capability:refact-computer-use";
const BROWSER_QA: &str = "builtin:capability:refact-browser-visual-qa";

/// Fenced Python examples: the code a guide asks the model to adapt.
fn python_examples(body: &str) -> Vec<&str> {
    body.split("```python\n")
        .skip(1)
        .map(|rest| rest.split_once("\n```").map_or(rest, |(code, _)| code))
        .collect()
}

#[test]
fn capability_examples_avoid_python_that_monty_rejects() {
    for entry in index()
        .iter()
        .filter(|entry| entry.kind == BuiltinSkillKind::Capability)
    {
        for code in python_examples(load_body(entry.id).unwrap()) {
            for line in code.lines().map(str::trim_start) {
                let words = line
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .collect::<Vec<_>>();
                // No generators, async iteration or context managers, method
                // decorators, or subclasses of built-in exceptions in Monty.
                assert!(
                    !line.starts_with('@')
                        && !words.contains(&"yield")
                        && !line.contains("async for ")
                        && !line.contains("async with ")
                        && !(words.first() == Some(&"class")
                            && (line.contains("Error)") || line.contains("Exception)"))),
                    "{}: {line}",
                    entry.id
                );
            }
        }
    }
}

/// `.name(` calls in an example: the methods a guide asks the model to use.
fn called_methods(code: &str) -> BTreeSet<&str> {
    code.match_indices('.')
        .filter_map(|(dot, _)| {
            let rest = &code[dot + 1..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            let name = &rest[..end];
            (end > 0 && !name.as_bytes()[0].is_ascii_digit() && rest[end..].starts_with('('))
                .then_some(name)
        })
        .collect()
}

/// `root.name(` calls such as `feeds.get(`: methods of one namespace file.
fn root_calls<'a>(text: &'a str, root: &str) -> Vec<&'a str> {
    let prefix = format!("{root}.");
    text.match_indices(&prefix)
        .filter(|(at, _)| {
            !text[..*at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        })
        .filter_map(|(at, _)| {
            let rest = &text[at + prefix.len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            (end > 0 && rest[end..].starts_with('(')).then_some(&rest[..end])
        })
        .collect()
}

/// Inline code spans outside fenced blocks.
fn inline_code(body: &str) -> Vec<&str> {
    let mut fenced = false;
    let mut spans = Vec::new();
    for line in body.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if !fenced {
            spans.extend(line.split('`').skip(1).step_by(2));
        }
    }
    spans
}

/// Keys of `# @help` entries, derived as the kernel's `help()` does.
fn facade_help_keys(source: &str) -> BTreeSet<&str> {
    source
        .lines()
        .filter_map(|line| line.trim().strip_prefix("# @help "))
        .filter_map(|header| {
            let header = header.trim();
            let named = header.strip_prefix("async ").unwrap_or(header).trim_start();
            named
                .split(|c: char| c == '(' || c.is_whitespace())
                .next()
                .filter(|key| !key.is_empty())
        })
        .collect()
}

#[test]
fn automation_guides_match_the_python_namespaces_they_teach() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../refact-python-kernel/src/facades");
    let read = |file: &str| fs::read_to_string(dir.join(file)).unwrap();
    let roots = ["browser", "desktop", "feeds"].map(|root| (root, read(&format!("{root}.py"))));
    let all = roots
        .iter()
        .fold(read("common.py"), |all, (_, source)| all + source);
    let help = facade_help_keys(&all);
    // Plain Python methods that examples may call on lists, dicts and modules.
    const PYTHON: &[&str] = &["append", "gather", "get", "items", "join"];
    for id in [COMPUTER_USE, BROWSER_QA] {
        let body = load_body(id).unwrap();
        for text in python_examples(body).into_iter().chain(inline_code(body)) {
            for name in called_methods(text) {
                assert!(
                    PYTHON.contains(&name) || all.contains(&format!("def {name}(")),
                    "{id}: `{text}` calls .{name}(), which no Python namespace defines"
                );
            }
            for (root, source) in &roots {
                for name in root_calls(text, root) {
                    assert!(
                        source.contains(&format!("def {name}(")),
                        "{id}: `{text}` calls {root}.{name}(), which {root}.py does not define"
                    );
                }
            }
        }
        for (start, _) in body.match_indices("help(\"") {
            let query = &body[start + 6..];
            let query = &query[..query.find('"').unwrap()];
            let name = query.strip_suffix('?').unwrap_or(query);
            if !roots
                .iter()
                .any(|(root, _)| name.split('.').next() == Some(*root))
            {
                continue;
            }
            let members = format!("{name}.");
            assert!(
                help.contains(name) || help.iter().any(|key| key.starts_with(&members)),
                "{id} points to help(\"{query}\"), which has no entry"
            );
        }
    }
}

#[test]
fn automation_guides_discover_live_namespaces_and_keep_browser_tools() {
    for id in [COMPUTER_USE, BROWSER_QA] {
        let entry = get(id).unwrap();
        assert_eq!(entry.kind, BuiltinSkillKind::Capability, "{id}");
        assert!(python_examples(load_body(id).unwrap()).len() >= 4, "{id}");
    }
    let desktop = python_examples(load_body(COMPUTER_USE).unwrap());
    assert!(desktop[0].contains("if \"desktop\" in tools():"));
    assert!(desktop[0].contains("help(\"desktop\")"));
    let browser = load_body(BROWSER_QA).unwrap();
    let first = python_examples(browser)[0];
    for name in ["browser", "feeds", "chrome"] {
        assert!(first.contains(&format!("\"{name}\"")), "{name}");
    }
    assert!(first.contains("in tools()") && first.contains("help(name"));
    for kept in [
        "await browser.new_tab(",
        "await feeds.subscribe(",
        "await chrome(request=",
        "acknowledge_session_generation",
        "await ui_probe(",
        "contrast_audit(level=\"AA\")",
        "update_baseline=False",
        "mark_elements",
        "image_region",
        "design_system",
    ] {
        assert!(browser.contains(kept), "browser guide lost {kept}");
    }
}
