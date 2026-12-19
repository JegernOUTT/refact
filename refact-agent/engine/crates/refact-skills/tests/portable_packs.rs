use std::path::Path;

use refact_skills::{
    load_skill_linked_file, resolve_skill, resolve_skills, select_relevant_skills, CommandSource,
    SkillCandidateStatus, SkillErrorCode, SkillRoot, SkillRoots, MAX_SKILL_BYTES,
};

fn pack(root: &Path, name: &str, content: impl AsRef<[u8]>) {
    let path = root.join(name);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("SKILL.md"), content).unwrap();
}

fn document(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\nInstructions")
}

#[tokio::test]
async fn resolves_foreign_fixtures_preserving_yaml_and_companion_files() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let roots = SkillRoots(vec![
        SkillRoot::new(fixtures.join("agent"), CommandSource::GlobalAgents),
        SkillRoot::new(fixtures.join("claude"), CommandSource::GlobalClaude),
    ]);
    let resolution = resolve_skills(&roots).await;
    assert_eq!(
        resolution
            .indices()
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["explain-code", "pdf-processing"]
    );
    let pdf = &resolution.winners["pdf-processing"].full;
    assert_eq!(
        pdf.allowed_tools,
        ["Bash(pdftotext:*)", "Bash(pdfinfo:*)", "Read"]
    );
    let fm = serde_yaml::Value::Mapping(pdf.frontmatter.clone());
    assert_eq!(fm["license"].as_str(), Some("Apache-2.0"));
    assert_eq!(fm["metadata"]["version"].as_str(), Some("1.0"));
    assert_eq!(fm["x-catalog"]["reviewed"].as_bool(), Some(true));
    assert!(
        load_skill_linked_file(&pdf.skill_dir, "./references/REFERENCE.md")
            .await
            .unwrap()
            .contains("extracting text")
    );
    assert!(pdf.body.contains("(assets/template.txt)"));
    assert_eq!(
        load_skill_linked_file(&pdf.skill_dir, "assets/template.txt")
            .await
            .unwrap(),
        "Portable asset: example PDF summary template.\n"
    );
    let explain = &resolution.winners["explain-code"].full;
    assert_eq!(
        explain.index.description,
        "Explain code with diagrams and analogies."
    );
    assert_eq!(
        explain.index.when_to_use.as_deref(),
        Some("When a reader asks what a piece of code does.")
    );
    assert_eq!(
        explain.allowed_tools,
        ["Read", "Bash(git log:*)", "Grep(foo, bar)"]
    );
    assert_eq!(
        explain.disallowed_tools,
        ["AskUserQuestion", "Bash(git push:*)"]
    );
    assert_eq!(explain.model.as_deref(), Some("inherit"));
    assert_eq!(explain.model_override(), None);
    assert_eq!(explain.context.as_deref(), Some("fork"));
    assert_eq!(explain.agent.as_deref(), Some("Explore"));
    assert!(explain.index.user_invocable && explain.index.disable_model_invocation);
    assert!(select_relevant_skills(
        &resolution.indices(),
        "Explain code diagrams analogies",
        2,
        0.1
    )
    .is_empty());
    let fm = serde_yaml::Value::Mapping(explain.frontmatter.clone());
    assert_eq!(fm["metadata"]["catalog"]["rank"].as_i64(), Some(2));
}

#[tokio::test]
async fn reports_shadowing_with_winner_path_and_does_not_let_invalid_packs_shadow() {
    let tmp = tempfile::tempdir().unwrap();
    let lo = tmp.path().join("home/.agents/skills");
    let mid = tmp.path().join("workspace/.agents/skills");
    let hi = tmp.path().join("worktree/.refact/skills");
    for (dir, text) in [
        (&lo, "User pack"),
        (&mid, "Workspace pack"),
        (&hi, "Checkout pack"),
    ] {
        pack(dir, "shared", document("shared", text));
    }
    pack(&hi, "broken", document("other", "Wrong name"));
    pack(
        &hi,
        "shared-tools",
        "---\nname: shared-tools\ndescription: Go\nallowed-tools: [Read, false]\n---\nBody",
    );
    let roots = SkillRoots(vec![
        SkillRoot::new(lo, CommandSource::GlobalAgents),
        SkillRoot::new(
            mid.clone(),
            CommandSource::ProjectAgents(tmp.path().join("workspace")),
        ),
        SkillRoot::new(
            mid.join("."),
            CommandSource::ProjectAgents(tmp.path().join("workspace")),
        ),
        SkillRoot::new(
            hi.clone(),
            CommandSource::ProjectRefact(tmp.path().join("worktree")),
        ),
    ]);
    let resolution = resolve_skills(&roots).await;
    assert_eq!(resolution.root_diagnostics.len(), 1);
    assert_eq!(
        resolution.root_diagnostics[0].reason.code,
        SkillErrorCode::DuplicateRoot
    );
    let winner = &resolution.winners["shared"];
    assert_eq!(winner.full.index.description, "Checkout pack");
    let shadowed: Vec<_> = resolution
        .candidates
        .iter()
        .filter_map(|c| match &c.status {
            SkillCandidateStatus::Shadowed {
                winner_path,
            } => Some(winner_path),
            _ => None,
        })
        .collect();
    assert_eq!(shadowed, [&winner.path, &winner.path]);
    let evidence = resolution
        .candidates
        .iter()
        .find(|c| c.id == "shared-tools")
        .unwrap();
    let wire = serde_json::to_value(evidence).unwrap();
    assert_eq!(wire["status"], "invalid");
    assert_eq!(wire["code"], "invalid_field");
    let roundtrip: refact_skills::SkillCandidate = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(roundtrip.status, evidence.status);
    assert!(wire["message"].as_str().unwrap().contains("allowed-tools"));
    assert!(
        matches!(resolution.candidates.iter().find(|c| c.id == "broken").unwrap().status,
        SkillCandidateStatus::Invalid { ref reason } if reason.code == SkillErrorCode::NameMismatch)
    );
    pack(
        &hi,
        "shared",
        "---\nname: shared\ndescription: null\n---\nBody",
    );
    let next = resolve_skills(&roots).await;
    let activated = resolve_skill(&roots, "shared").await.unwrap();
    assert_eq!(next.indices()[0].description, "Workspace pack");
    assert_eq!(next.winners["shared"].path, activated.path);
}

#[tokio::test]
async fn refreshes_after_add_edit_and_delete_and_enforces_whole_file_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let roots = SkillRoots(vec![SkillRoot::new(
        tmp.path().join("skills"),
        CommandSource::GlobalRefact,
    )]);
    let root = &roots.0[0].path;
    assert!(resolve_skills(&roots).await.indices().is_empty());
    pack(
        root,
        "Legacy_name.v2",
        format!(
            "---\nname: Legacy_name.v2\ndescription: First\nx-note: {}\n---\nBody",
            "y".repeat(20000)
        ),
    );
    assert_eq!(
        resolve_skills(&roots).await.indices()[0].description,
        "First"
    );
    pack(root, "Legacy_name.v2", document("Legacy_name.v2", "Edited"));
    assert_eq!(
        resolve_skill(&roots, "Legacy_name.v2")
            .await
            .unwrap()
            .full
            .index
            .description,
        "Edited"
    );
    let mut body = document("Legacy_name.v2", "At limit");
    body.extend(std::iter::repeat_n(
        'x',
        MAX_SKILL_BYTES as usize - body.len(),
    ));
    pack(root, "Legacy_name.v2", &body);
    assert_eq!(resolve_skills(&roots).await.indices().len(), 1);
    body.push('x');
    pack(root, "Legacy_name.v2", body);
    let result = resolve_skills(&roots).await;
    assert!(result.indices().is_empty());
    assert!(
        matches!(result.candidates[0].status, SkillCandidateStatus::Invalid { ref reason } if reason.code == SkillErrorCode::TooLarge)
    );
    assert!(resolve_skill(&roots, "Legacy_name.v2").await.is_none());
    std::fs::remove_dir_all(root.join("Legacy_name.v2")).unwrap();
    assert!(resolve_skills(&roots).await.candidates.is_empty());
}

#[tokio::test]
async fn keeps_plugin_namespaces_separate_and_reports_unsafe_files() {
    let tmp = tempfile::tempdir().unwrap();
    let plain = tmp.path().join("plain");
    let plugin = tmp.path().join("plugin");
    let another = tmp.path().join("another");
    let roots = SkillRoots(vec![
        SkillRoot::new(plain.clone(), CommandSource::GlobalRefact),
        SkillRoot::new(
            plugin.clone(),
            CommandSource::InstalledPlugin("first".into()),
        ),
        SkillRoot::new(
            another.clone(),
            CommandSource::InstalledPlugin("second".into()),
        ),
    ]);
    for (r, d) in [
        (&plain, "Plain"),
        (&plugin, "First plugin"),
        (&another, "Second plugin"),
    ] {
        pack(r, "run", document("run", d));
    }
    let weird = plain.join("wrong-case");
    std::fs::create_dir(&weird).unwrap();
    std::fs::write(weird.join("skill.md"), document("wrong-case", "Invalid")).unwrap();
    pack(&plain, "bad-encoding", [0xff]);
    let res = resolve_skills(&roots).await;
    assert_eq!(
        res.winners.keys().map(String::as_str).collect::<Vec<_>>(),
        ["first:run", "run", "second:run"]
    );
    assert_eq!(
        resolve_skill(&roots, "second:run")
            .await
            .unwrap()
            .full
            .index
            .description,
        "Second plugin"
    );
    assert!(resolve_skill(&roots, "first:../run").await.is_none());
    for (id, code) in [
        ("wrong-case", SkillErrorCode::MissingSkillFile),
        ("bad-encoding", SkillErrorCode::NotUtf8),
    ] {
        assert!(
            matches!(res.candidates.iter().find(|c| c.id == id).unwrap().status,
            SkillCandidateStatus::Invalid { ref reason } if reason.code == code)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_escaping_roots_symlink_packs_symlink_headers_and_companions() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let checkout = tmp.path().join("checkout");
    let outside = tmp.path().join("outside");
    let root = checkout.join("skills");
    pack(&outside, "escape", document("escape", "Outside"));
    pack(&root, "safe", document("safe", "Inside"));
    symlink(&outside, checkout.join("escaping-root")).unwrap();
    symlink(outside.join("escape"), root.join("escape")).unwrap();
    std::fs::create_dir(root.join("link-file")).unwrap();
    symlink(
        outside.join("escape/SKILL.md"),
        root.join("link-file/SKILL.md"),
    )
    .unwrap();
    let roots = SkillRoots(vec![
        SkillRoot::within(
            checkout.join("escaping-root"),
            &checkout,
            CommandSource::GlobalRefact,
        ),
        SkillRoot::within(root.clone(), &checkout, CommandSource::GlobalRefact),
    ]);
    let res = resolve_skills(&roots).await;
    assert_eq!(res.indices().len(), 1);
    assert_eq!(
        res.root_diagnostics[0].reason.code,
        SkillErrorCode::UnsafePath
    );
    for id in ["escape", "link-file"] {
        assert!(
            matches!(res.candidates.iter().find(|c| c.id == id).unwrap().status,
            SkillCandidateStatus::Invalid { ref reason } if reason.code == SkillErrorCode::UnsafePath)
        );
        assert!(resolve_skill(&roots, id).await.is_none());
    }
    let base = &res.winners["safe"].full.skill_dir;
    symlink(outside.join("escape"), base.join("references")).unwrap();
    std::fs::write(base.join("big.md"), vec![b'x'; 50 * 1024 + 1]).unwrap();
    for path in [
        "references/SKILL.md",
        "../escape/SKILL.md",
        r"..\escape\SKILL.md",
        "C:/absolute",
        "/absolute",
        "big.md",
    ] {
        assert!(load_skill_linked_file(base, path).await.is_none(), "{path}");
    }
}

#[tokio::test]
async fn distinguishes_format_specific_validation_and_rejects_malformed_claude_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let portable = tmp.path().join("portable");
    let claude = tmp.path().join("claude");
    let roots = SkillRoots(vec![
        SkillRoot::new(portable.clone(), CommandSource::GlobalAgents),
        SkillRoot::new(claude.clone(), CommandSource::GlobalClaude),
    ]);
    pack(
        &portable,
        "Mixed_name",
        document("Mixed_name", "Legacy only"),
    );
    pack(
        &portable,
        "valid-name",
        "---\nname: valid-name\ndescription: Test\nmetadata: {version: 1}\n---\nBody",
    );
    pack(
        &claude,
        "plain",
        "\nA description derived from the first non-blank line.\n",
    );
    pack(&claude, "bad-yaml", "---\nname: [\n---\nCannot fall back");
    pack(
        &claude,
        "bad-tools",
        "---\nallowed-tools: Bash(git log:*\n---\nCannot fall back",
    );
    pack(
        &claude,
        "bad-invocation",
        "---\ndisable-model-invocation: 'true'\n---\nCannot fall back",
    );
    let res = resolve_skills(&roots).await;
    assert_eq!(res.indices().len(), 1);
    assert_eq!(
        res.indices()[0].description,
        "A description derived from the first non-blank line."
    );
    for (id, code) in [
        ("Mixed_name", SkillErrorCode::InvalidId),
        ("valid-name", SkillErrorCode::InvalidField),
        ("bad-yaml", SkillErrorCode::Frontmatter),
        ("bad-tools", SkillErrorCode::InvalidField),
        ("bad-invocation", SkillErrorCode::InvalidField),
    ] {
        assert!(
            matches!(res.candidates.iter().find(|c| c.id == id).unwrap().status, SkillCandidateStatus::Invalid { ref reason } if reason.code == code)
        );
        assert!(resolve_skill(&roots, id).await.is_none());
    }
}
