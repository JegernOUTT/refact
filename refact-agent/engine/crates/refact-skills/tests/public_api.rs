use refact_skills::{
    load_skill_full, load_skill_indices, load_skill_linked_file, select_relevant_skills,
    validate_skill_id, CommandSource, ExtDirs, SkillFull, SkillIndex,
};
use serde_json::json;

#[tokio::test]
async fn consumer_loads_and_matches_a_skill_without_engine_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("demo-plugin");
    let skill_dir = root.join("skills").join("review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review Rust code\nallowed-tools: [search]\n---\n@include notes.md\n",
    )
    .unwrap();
    std::fs::write(skill_dir.join("notes.md"), "Review for regressions.").unwrap();
    let roots = ExtDirs {
        global_dirs: vec![],
        installed_dirs: vec![root],
        project_dirs: vec![],
    };

    validate_skill_id("review").unwrap();
    let index: Vec<SkillIndex> = load_skill_indices(&roots).await;
    assert_eq!(index.len(), 1);
    assert_eq!(
        select_relevant_skills(&index, "Review Rust code", 1, 1.0),
        vec!["demo-plugin:review"]
    );
    assert!(matches!(
        &index[0].source,
        CommandSource::InstalledPlugin(name) if name == "demo-plugin"
    ));
    let full: SkillFull = load_skill_full(&roots, "demo-plugin:review").await.unwrap();
    assert_eq!(
        serde_json::to_value(&full).unwrap(),
        json!({
            "index": {
                "name": "demo-plugin:review",
                "description": "Review Rust code",
                "user_invocable": true,
                "source": {"InstalledPlugin": "demo-plugin"},
            },
            "frontmatter": {"name": "review", "description": "Review Rust code", "allowed-tools": ["search"]},
            "argument_hint": "",
            "allowed_tools": ["search"],
            "model": null,
            "context": null,
            "agent": null,
            "body": "@include notes.md\n",
            "skill_dir": dunce::canonicalize(skill_dir).unwrap(),
        })
    );
    assert_eq!(
        load_skill_linked_file(&full.skill_dir, "notes.md")
            .await
            .as_deref(),
        Some("Review for regressions.")
    );
}
