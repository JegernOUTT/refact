use refact_skills::pack_source::*;

fn pack(name: &str, body: &str) -> Vec<u8> {
    format!("---\nname: {name}\ndescription: Format meeting notes\n---\n{body}").into_bytes()
}

fn source(raw: &str, git_ref: Option<&str>, path: Option<&str>) -> Result<PackSource, SourceError> {
    SourceRequest {
        source: raw.into(),
        git_ref: git_ref.map(str::to_owned),
        path: path.map(str::to_owned),
    }
    .parse()
}

#[test]
fn canonical_selectors_distinguish_supported_transports() {
    assert!(matches!(
        source(
            "https://codeberg.org/team/notes.git",
            Some("release/stable"),
            Some("skills/notes")
        ),
        Ok(PackSource::Git { .. })
    ));
    assert!(matches!(
        source("https://downloads.example.org/notes.zip", None, None),
        Ok(PackSource::Bundle { .. })
    ));
    assert!(
        matches!(source("https://github.com/team/notes/tree/main/skills/notes", None, None), Ok(PackSource::Git { git_ref: Some(r), path, .. }) if r == "main" && path == "skills/notes")
    );
    assert!(
        matches!(source("./packs/notes", None, None), Ok(PackSource::Local { path }) if path == "packs/notes")
    );
    assert!(
        matches!(source("marketplace:source/notes", None, None), Ok(PackSource::Marketplace { id, item: Some(item) }) if id == "source" && item == "notes")
    );
    for url in [
        "git@host.example:owner/repo",
        "ssh://host.example/repo",
        "file:///repo",
        "http://host.example/a",
        "https://127.0.0.1/repo",
    ] {
        assert_eq!(
            source(url, None, None),
            Err(SourceError::UnsupportedTransport),
            "{url}"
        );
    }
    for url in [
        "https://example.org/repo?token=secret",
        "https://user@example.org/%2e%2e/repo",
        "https://example.org/../repo",
    ] {
        assert_eq!(
            source(url, None, None),
            Err(SourceError::InvalidSource),
            "{url}"
        );
    }
    for url in ["https://files.example/opaque", "https://files.example/"] {
        assert!(matches!(
            source(url, None, None),
            Ok(PackSource::Bundle { .. })
        ));
    }
    assert!(
        matches!(source("https://forge.example/team/group/notes/-/blob/v1/skills/notes/SKILL.md", None, None),
        Ok(PackSource::Git { repository, git_ref: Some(r), path }) if r == "v1" && path == "skills/notes" && repository.as_str() == "https://forge.example/team/group/notes")
    );
    assert!(
        matches!(source("https://codeberg.org/team/notes/src/tag/v1/skills/notes", None, None),
        Ok(PackSource::Git { git_ref: Some(r), path, .. }) if r == "refs/tags/v1" && path == "skills/notes")
    );
    assert!(source("https://example.org/team/repo", Some("main:other"), None).is_err());
    assert!(source("https://example.org/team/repo", None, Some("../../secret")).is_err());
}

#[test]
fn stable_inspection_omits_bodies_and_selection_requires_an_exact_candidate() {
    let fixture = |notes: &[u8], revision| {
        let mut tree = SourceTree::default();
        tree.insert("skills/a/SKILL.md".into(), pack("a", "private body"))
            .unwrap();
        tree.insert("skills/a/notes.txt".into(), notes.to_vec())
            .unwrap();
        tree.insert("skills/b/SKILL.md".into(), pack("b", "another body"))
            .unwrap();
        resolve_tree(tree, "canonical-source", Some(revision)).unwrap()
    };
    let packs = fixture(b"same", "rev1");
    assert_eq!(packs.len(), 2);
    let metadata = serde_json::to_string(&packs[0].metadata).unwrap();
    assert!(!metadata.contains("private body"));
    assert!(!metadata.contains("notes.txt"));
    let candidate = packs[0].metadata.candidate_id.clone();
    assert_eq!(candidate, fixture(b"same", "rev1")[0].metadata.candidate_id);
    assert!(matches!(select(packs, None), Err(SourceError::Ambiguous)));
    assert!(matches!(
        select(fixture(b"changed", "rev1"), Some(&candidate)),
        Err(SourceError::StaleCandidate)
    ));
    assert!(matches!(
        select(fixture(b"same", "rev2"), Some(&candidate)),
        Err(SourceError::StaleCandidate)
    ));
    let selected = select(fixture(b"same", "rev1"), Some(&candidate)).unwrap();
    assert_eq!(selected.metadata.name, "a");
    assert_eq!(selected.files.len(), 2);
}

#[tokio::test]
async fn local_pack_resolution_is_contained_and_rejects_ambiguous_path_spellings() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("notes");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), pack("notes", "local instructions")).unwrap();
    let tree = directory_tree(root.path(), "notes").await.unwrap();
    assert_eq!(
        select(resolve_tree(tree, "local", None).unwrap(), None)
            .unwrap()
            .metadata
            .name,
        "notes"
    );
    assert!(matches!(
        directory_tree(root.path(), "../notes").await,
        Err(SourceError::UnsafePath)
    ));
    let mut tree = SourceTree::default();
    tree.insert("Pack/SKILL.md".into(), pack("Pack", "x"))
        .unwrap();
    assert_eq!(
        tree.insert("pack/info".into(), vec![]),
        Err(SourceError::UnsafePath)
    );
    assert_eq!(
        tree.insert("pack/../../.git/config".into(), vec![]),
        Err(SourceError::UnsafePath)
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("notes", root.path().join("redirect")).unwrap();
        assert!(matches!(
            directory_tree(root.path(), "redirect").await,
            Err(SourceError::UnsafePath)
        ));
        std::os::unix::fs::symlink("/dev/null", dir.join("external")).unwrap();
        assert!(matches!(
            directory_tree(root.path(), "notes").await,
            Err(SourceError::UnsafePath)
        ));
    }
}

#[test]
fn modes_are_not_lost_when_scoping_or_hashing_a_candidate() {
    fn candidate(executable: bool) -> ResolvedPack {
        let mut tree = SourceTree::default();
        tree.insert("packs/example/SKILL.md".into(), pack("example", "Fixture"))
            .unwrap();
        tree.insert_regular(
            "packs/example/check".into(),
            b"preview".to_vec(),
            executable,
        )
        .unwrap();
        let tree = tree.scoped("packs").unwrap();
        select(resolve_tree(tree, "fixture", None).unwrap(), None).unwrap()
    }
    let plain = candidate(false);
    let runnable = candidate(true);
    assert_eq!(plain.files, runnable.files);
    assert_eq!(
        runnable.executable.into_iter().collect::<Vec<_>>(),
        ["check"]
    );
    assert_ne!(plain.metadata.candidate_id, runnable.metadata.candidate_id);
}
