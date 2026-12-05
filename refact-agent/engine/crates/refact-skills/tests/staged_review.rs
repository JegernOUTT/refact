use refact_skills::{
    preflight::{
        requirements_from_frontmatter, CheckKind, EnvName, Observation, Observations, Requirements,
        Status,
    },
    staged_review::{
        build_report, snapshot_digest, AuditClaim, PreviewExcerpt, Provenance, ReviewChange,
        ReviewError, ReviewFile, ReviewInput, StagedFile, MAX_FILES, MAX_PREVIEW_BYTES,
        MAX_PREVIEW_LINES, MAX_PREREQUISITE_NAMES, MAX_SNAPSHOT_BYTES,
    },
};
use serde_json::json;

fn file<'a>(path: &'a str, bytes: &'a [u8]) -> StagedFile<'a> {
    StagedFile {
        path,
        bytes,
        executable: false,
        preview: None,
    }
}

fn input<'a>(
    files: &'a [StagedFile<'a>],
    requirements: &'a Requirements,
    observations: &'a Observations,
) -> ReviewInput<'a> {
    ReviewInput {
        name: "Project checks",
        provenance: Provenance {
            source: "Example Catalog project-checks",
            revision: Some("revision-1"),
        },
        files,
        installed: None,
        requirements,
        observations,
        audit: None,
    }
}

fn paths(files: &[ReviewFile]) -> Vec<&str> {
    files.iter().map(|file| file.path.as_str()).collect()
}

#[test]
fn exact_digest_has_stable_framing_and_covers_even_unlisted_files() {
    assert_eq!(
        snapshot_digest(&[file("SKILL.md", b"a\r\nb")]).unwrap(),
        "sha256:28baef6e8e88b70fb1bb93ad6d25e5ff92b3df3325e1e5b6087576899bc8dc94"
    );
    let original = [file("asset.bin", b"\xff\0v1"), file("SKILL.md", b"a\r\nb")];
    let reordered = [file("SKILL.md", b"a\r\nb"), file("asset.bin", b"\xff\0v1")];
    let requirements = Requirements::default();
    let observations = Observations::default();
    let first = build_report(input(&original, &requirements, &observations)).unwrap();
    let second = build_report(input(&reordered, &requirements, &observations)).unwrap();
    assert_eq!(first, second);
    assert!(first.inventory.scripts.is_empty());
    assert_eq!(first.digest, snapshot_digest(&original).unwrap());
    for variant in [
        [file("asset.bin", b"\xff\0v2"), file("SKILL.md", b"a\r\nb")],
        [file("asset.bin", b"\xff\0v1"), file("SKILL.md", b"a\nb")],
        [file("Asset.bin", b"\xff\0v1"), file("SKILL.md", b"a\r\nb")],
        [
            StagedFile {
                executable: true,
                ..file("asset.bin", b"\xff\0v1")
            },
            file("SKILL.md", b"a\r\nb"),
        ],
    ] {
        assert_ne!(first.digest, snapshot_digest(&variant).unwrap());
    }
    assert_ne!(first.digest, snapshot_digest(&original[1..]).unwrap());
}

#[test]
fn inventories_are_sorted_and_manifest_entrypoints_are_visible() {
    let manifest = br#"{
      "schema_version":1,"tools":[{
        "id":"sample/check@v1","description":"Check a fixture.","entrypoint":"lib/entry.fixture",
        "input_schema":{"type":"object","additionalProperties":false},
        "limits":{"timeout_ms":10,"max_input_bytes":64,"max_output_bytes":64}
      }]
    }"#;
    let files = [
        file("scripts/untyped", b"\0"),
        file("tools.json", manifest),
        file("lib/entry.fixture", b"# fixture"),
        file("hooks/pre-update.sh", b"#!/bin/sh"),
        file("assets/logo.png", b"\xff\0"),
        file("hooks.json", b"{}"),
        file("HOOK.md", b"# Fixture hook"),
        file("check.PY", b"# fixture"),
        file("lib/shebang", b"#!/sample"),
        StagedFile {
            executable: true,
            ..file("lib/mode-only", b"\0")
        },
    ];
    let requirements = Requirements::default();
    let observations = Observations::default();
    let report = build_report(input(&files, &requirements, &observations)).unwrap();
    assert_eq!(
        paths(&report.inventory.scripts),
        [
            "check.PY",
            "lib/entry.fixture",
            "lib/mode-only",
            "lib/shebang",
            "scripts/untyped",
        ]
    );
    assert_eq!(
        paths(&report.inventory.hooks),
        ["HOOK.md", "hooks.json", "hooks/pre-update.sh"]
    );
    assert_eq!(paths(&report.inventory.manifests), ["tools.json"]);
    assert_eq!(report.change, ReviewChange::Install);

    // Inventory is evidence of a file, not validation of its declarations.
    let invalid = [file("tools.json", b"not JSON")];
    let invalid_report = build_report(input(&invalid, &requirements, &observations)).unwrap();
    assert_eq!(paths(&invalid_report.inventory.manifests), ["tools.json"]);
}

#[test]
fn preflight_retains_missing_unknown_and_grouped_alternatives_without_values() {
    let frontmatter = serde_yaml::from_str(
        "compatibility: Private compatibility prose at /home/internal-stage
metadata:
  openclaw:
    os: [linux, darwin]
    requires:
      bins: [git]
      anyBins: [node, bun]
      env: [SAMPLE_TOKEN]",
    )
    .unwrap();
    let mut requirements = requirements_from_frontmatter(&frontmatter).unwrap();
    requirements.runtimes.push("python".into());
    let observations = Observations {
        platforms: [("linux".into(), Observation::Present)].into(),
        binaries: [
            ("git".into(), Observation::Absent),
            ("node".into(), Observation::Absent),
        ]
        .into(),
        environment: [(
            EnvName::new("UNRELATED_NAME").unwrap(),
            Observation::Present,
        )]
        .into(),
        ..Observations::default()
    };
    let files = [file(
        "scripts/example.sh",
        b"SAMPLE_TOKEN=private-example-value",
    )];
    let report = build_report(input(&files, &requirements, &observations)).unwrap();
    let preflight = &report.prerequisites;
    assert_eq!(preflight.status, Status::Missing);
    assert_eq!(
        preflight
            .checks
            .iter()
            .map(|check| (check.kind, check.status))
            .collect::<Vec<_>>(),
        [
            (CheckKind::PlatformAnyOf, Status::Met),
            (CheckKind::Binary, Status::Missing),
            (CheckKind::BinaryAnyOf, Status::Unknown),
            (CheckKind::Runtime, Status::Unknown),
            (CheckKind::Environment, Status::Unknown),
        ]
    );
    let wire = serde_json::to_value(report).unwrap();
    assert_eq!(
        wire["prerequisites"]["checks"][4]["names"],
        json!([{
            "name": "SAMPLE_TOKEN", "observation": "unknown"
        }])
    );
    assert_eq!(
        wire["inventory"]["scripts"],
        json!([{"path": "scripts/example.sh", "executable": false}])
    );
    let wire = wire.to_string();
    for private in [
        "/home/internal-stage",
        "UNRELATED_NAME",
        "private-example-value",
        "compatibility",
    ] {
        assert!(!wire.contains(private));
    }
}

#[test]
fn updates_distinguish_removal_overwrite_mode_changes_and_additions() {
    let requirements = Requirements::default();
    let observations = Observations::default();
    let files = [
        file("unchanged.txt", b"unchanged"),
        file("new.txt", b"added"),
        file("mode.txt", b"unchanged bytes"),
        file("changed.txt", b"changed beyond the preview"),
    ];
    let installed = [
        file("z-obsolete.txt", b"old"),
        file("changed.txt", b"changed beyond the old preview"),
        file("unchanged.txt", b"unchanged"),
        StagedFile {
            executable: true,
            ..file("mode.txt", b"unchanged bytes")
        },
        file("a-obsolete.txt", b"old"),
    ];
    let mut request = input(&files, &requirements, &observations);
    request.installed = Some(&installed);
    let report = build_report(request).unwrap();
    assert_eq!(
        serde_json::to_value(report.change).unwrap(),
        json!({
            "kind": "update",
            "destructive": true,
            "addedFiles": ["new.txt"],
            "changedFiles": ["changed.txt", "mode.txt"],
            "removedFiles": ["a-obsolete.txt", "z-obsolete.txt"]
        })
    );

    let mut overwrite = input(&files, &requirements, &observations);
    overwrite.installed = Some(&installed[1..4]);
    assert!(
        matches!(build_report(overwrite).unwrap().change, ReviewChange::Update {
        destructive: true, removed_files, ..
    } if removed_files.is_empty())
    );

    let mut additions_only = input(&files, &requirements, &observations);
    additions_only.installed = Some(&files[..1]);
    assert!(
        matches!(build_report(additions_only).unwrap().change, ReviewChange::Update {
        destructive: false, removed_files, changed_files, ..
    } if removed_files.is_empty() && changed_files.is_empty())
    );
}

#[test]
fn previews_are_opt_in_bounded_on_character_and_line_boundaries_and_not_identity() {
    let text = format!("{}🌱tail", "a".repeat(MAX_PREVIEW_BYTES - 1));
    let lines = "line\r\n".repeat(MAX_PREVIEW_LINES + 4);
    let crlf_at_byte_limit = format!("{}\r\nmore", "b".repeat(MAX_PREVIEW_BYTES - 1));
    let files = [
        StagedFile {
            preview: Some(PreviewExcerpt {
                text: &text,
                truncated: false,
            }),
            ..file("scripts/bytes.sh", text.as_bytes())
        },
        StagedFile {
            preview: Some(PreviewExcerpt {
                text: &crlf_at_byte_limit,
                truncated: false,
            }),
            ..file("scripts/crlf.sh", crlf_at_byte_limit.as_bytes())
        },
        StagedFile {
            preview: Some(PreviewExcerpt {
                text: &lines,
                truncated: false,
            }),
            ..file("scripts/lines.sh", lines.as_bytes())
        },
        StagedFile {
            preview: Some(PreviewExcerpt {
                text: "# caller supplied excerpt",
                truncated: true,
            }),
            ..file("scripts/short.sh", b"# caller supplied excerpt\nnot shown")
        },
        StagedFile {
            preview: Some(PreviewExcerpt {
                text: "unexpected\0binary",
                truncated: false,
            }),
            ..file("scripts/unprintable.sh", b"unexpected\0binary")
        },
    ];
    let report = build_report(input(
        &files,
        &Requirements::default(),
        &Observations::default(),
    ))
    .unwrap();
    let scripts = &report.inventory.scripts;
    assert_eq!(
        scripts[0].preview.as_ref().unwrap().text,
        "a".repeat(MAX_PREVIEW_BYTES - 1)
    );
    assert_eq!(
        scripts[1].preview.as_ref().unwrap().text,
        "b".repeat(MAX_PREVIEW_BYTES - 1)
    );
    assert_eq!(
        scripts[2].preview.as_ref().unwrap().text,
        format!("{}line", "line\r\n".repeat(MAX_PREVIEW_LINES - 1))
    );
    assert!(scripts[..4]
        .iter()
        .all(|file| file.preview.as_ref().unwrap().truncated));
    assert!(scripts[4].preview.is_none());
    let same_content = files.map(|file| StagedFile {
        preview: None,
        ..file
    });
    assert_eq!(report.digest, snapshot_digest(&same_content).unwrap());
}

#[test]
fn unsafe_labels_and_oversize_inputs_fail_without_echoing_private_values() {
    for path in [
        "/home/private-path",
        r"C:\private-path",
        "../private-path",
        "a/./b",
        "x//y",
        "x\u{202e}y",
    ] {
        let err = snapshot_digest(&[file(path, b"")]).unwrap_err();
        assert_eq!(err, ReviewError::InvalidRelativePath);
        assert!(!err.to_string().contains(path));
    }
    assert_eq!(
        snapshot_digest(&[file("a", b""), file("a", b"different")]),
        Err(ReviewError::DuplicatePath)
    );
    let too_many = (0..=MAX_FILES)
        .map(|_| file("same", b""))
        .collect::<Vec<_>>();
    assert_eq!(snapshot_digest(&too_many), Err(ReviewError::TooManyFiles));
    let payload = vec![0; MAX_SNAPSHOT_BYTES / 2];
    assert_eq!(
        snapshot_digest(&[file("a", &payload), file("b", &payload), file("c", b"!")]),
        Err(ReviewError::TooManyBytes)
    );

    let observations = Observations::default();
    let too_many_requirements = Requirements {
        all_binaries: vec!["git".into(); MAX_PREREQUISITE_NAMES + 1],
        ..Requirements::default()
    };
    assert_eq!(
        build_report(input(&[], &too_many_requirements, &observations)),
        Err(ReviewError::TooManyPrerequisites)
    );
    let unsafe_requirements = Requirements {
        all_binaries: vec!["/home/private-path/bin".into()],
        ..Requirements::default()
    };
    assert_eq!(
        build_report(input(&[], &unsafe_requirements, &observations)),
        Err(ReviewError::InvalidPrerequisiteName)
    );

    let requirements = Requirements::default();
    let mut request = input(&[], &requirements, &observations);
    request.provenance.source = "https://user:password@example.test/internal?token=private";
    let err = build_report(request).unwrap_err();
    assert_eq!(err, ReviewError::InvalidDisplayLabel);
    assert!(!err.to_string().contains("password"));

    let mut request = input(&[], &requirements, &observations);
    let invalid_installed = [file("/home/private-baseline", b"")];
    request.installed = Some(&invalid_installed);
    assert_eq!(build_report(request), Err(ReviewError::InvalidRelativePath));
}

#[test]
fn audits_are_exactly_scoped_attributed_claims_not_review_decisions() {
    let requirements = Requirements::default();
    let observations = Observations::default();
    let files = [file("SKILL.md", b"staged content")];
    let digest = snapshot_digest(&files).unwrap();
    let unaudited = build_report(input(&files, &requirements, &observations)).unwrap();
    let mut request = input(&files, &requirements, &observations);
    request.audit = Some(AuditClaim {
        digest: &digest,
        issuer: "Example Auditor",
        label: "Reported reviewed",
    });
    let mut audited = build_report(request).unwrap();
    assert_eq!(
        serde_json::to_value(audited.audit.take()).unwrap(),
        json!({
            "issuer": "Example Auditor", "label": "Reported reviewed"
        })
    );
    assert_eq!(audited, unaudited);

    let new = [file("SKILL.md", b"different staged content")];
    let mut request = input(&new, &requirements, &observations);
    request.audit = Some(AuditClaim {
        digest: &digest,
        issuer: "Example Auditor",
        label: "Stale",
    });
    assert!(build_report(request).unwrap().audit.is_none());

    let mut request = input(&files, &requirements, &observations);
    request.audit = Some(AuditClaim {
        digest: &digest,
        issuer: "/home/private-issuer",
        label: "Reported",
    });
    assert_eq!(build_report(request).unwrap(), unaudited);
}
