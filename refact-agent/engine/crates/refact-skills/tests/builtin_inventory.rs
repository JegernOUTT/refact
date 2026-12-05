use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use refact_skills::builtin::{
    index, load_body, startup_skill_id, BuiltinSkillKind, BuiltinSkillProvenance,
};
use refact_skills::{validate_skill_id, validate_skill_invocation_id};
use serde::Deserialize;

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
