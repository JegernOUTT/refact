use refact_skills::install_plan::{
    prepare_update, StageError, StagedSkill, TreeEntry, TreeError, TreeSnapshot, UpdateConflict,
    UpdatePlan,
};
use refact_skills::provenance::{
    GitHubRequest, InstallScope, InstalledSkill, InstalledSkillId, PackageRequest, ProvenanceError,
    RequestedSelector, ResolvedRevision, Sha256Digest, UpdateTracking,
};
use serde_json::{json, Value};

const ORIGINAL: &[u8] = include_bytes!("fixtures/installed_skill/SKILL.md");
const RECEIPT: &str = include_str!("fixtures/installed_skill/receipt-v1.json");
const INSTALLED_AT: u64 = 1_700_000_001_000;
const UPDATE_AT: u64 = 1_700_000_010_000;
const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn file<'a>(path: &'a str, bytes: &'a [u8]) -> TreeEntry<'a> {
    TreeEntry::File {
        path,
        bytes,
        executable: false,
    }
}

fn dir(path: &str) -> TreeEntry<'_> {
    TreeEntry::Directory {
        path,
    }
}

fn one_file(bytes: &[u8]) -> TreeSnapshot {
    TreeSnapshot::from_entries([file("SKILL.md", bytes)]).unwrap()
}

fn id(scope: InstallScope) -> InstalledSkillId {
    InstalledSkillId::new(scope, "notes").unwrap()
}

fn github(revision: GitHubRequest) -> RequestedSelector {
    RequestedSelector::GitHub {
        owner: "example".into(),
        repo: "skill-packs".into(),
        path: "packs/notes".into(),
        revision,
    }
}

fn branch() -> RequestedSelector {
    github(GitHubRequest::Branch {
        name: "release/stable".into(),
    })
}

fn commit(oid: &str) -> ResolvedRevision {
    ResolvedRevision::GitHub {
        commit: oid.into(),
    }
}

fn fixture_receipt() -> InstalledSkill {
    serde_json::from_str(RECEIPT).unwrap()
}

#[test]
fn staged_bytes_produce_the_golden_receipt_and_round_trip() {
    let fixture = fixture_receipt();
    let staged = StagedSkill::new(branch(), commit(COMMIT_A), one_file(ORIGINAL)).unwrap();
    let receipt = staged.initial_record(id(InstallScope::Local), INSTALLED_AT);
    assert_eq!(receipt, fixture);
    assert_eq!(receipt.id().name(), "notes");
    assert_eq!(receipt.id().scope(), InstallScope::Local);
    assert_eq!(receipt.requested().tracking(), UpdateTracking::Floating);
    assert_eq!(receipt.installed_at_ms(), INSTALLED_AT);
    assert_eq!(receipt.updated_at_ms(), INSTALLED_AT);
    assert_eq!(
        serde_json::to_value(receipt).unwrap(),
        serde_json::from_str::<Value>(RECEIPT).unwrap()
    );
}

#[test]
fn durable_records_reject_unsupported_malformed_or_secret_bearing_input() {
    for (pointer, value) in [
        ("/schema_version", json!(2)),
        ("/id/scope", json!("project:/private/checkout")),
        ("/id/name", json!("../../notes")),
        ("/id/name", json!("NUL.txt")),
        ("/requested/repo", json!("Skill-Packs.git")),
        (
            "/requested/owner",
            json!("https://user:mock-secret@github.com/org"),
        ),
        ("/requested/path", json!("packs/%2e%2e/notes")),
        ("/requested/revision/name", json!("main?token=mock-secret")),
        ("/requested/revision/name", json!("refs/tags/not-a-branch")),
        ("/resolved/commit", json!("aaaaaaa")),
        ("/resolved/commit", json!("A".repeat(40))),
        ("/tree_digest", json!("ff")),
        ("/updated_at_ms", json!(INSTALLED_AT - 1)),
    ] {
        let mut wire: Value = serde_json::from_str(RECEIPT).unwrap();
        *wire.pointer_mut(pointer).unwrap() = value;
        let error = serde_json::from_value::<InstalledSkill>(wire).unwrap_err();
        assert!(
            !error.to_string().contains("mock-secret"),
            "{pointer}: {error}"
        );
    }
    for pointer in ["", "/id", "/requested", "/requested/revision", "/resolved"] {
        let mut wire: Value = serde_json::from_str(RECEIPT).unwrap();
        wire.pointer_mut(pointer).unwrap()["authorization"] = json!("mock-secret");
        assert!(serde_json::from_value::<InstalledSkill>(wire).is_err());
    }
    let mut wire: Value = serde_json::from_str(RECEIPT).unwrap();
    wire["requested"]["revision"] = json!({"kind": "default_branch", "url": "mock-secret"});
    assert!(serde_json::from_value::<InstalledSkill>(wire).is_err());

    let mismatch = github(GitHubRequest::Commit {
        oid: COMMIT_A.into(),
    });
    assert_eq!(
        StagedSkill::new(mismatch, commit(COMMIT_B), one_file(ORIGINAL)),
        Err(StageError::Provenance(ProvenanceError::InvalidResolution)),
    );
    assert_eq!(
        StagedSkill::new(
            branch(),
            commit(COMMIT_B),
            TreeSnapshot::from_entries([dir("SKILL.md")]).unwrap()
        ),
        Err(StageError::MissingSkillFile),
    );
}

#[test]
fn prepare_update_refuses_to_infer_a_source_and_binds_local_drift() {
    let receipt = fixture_receipt();
    let local = one_file(ORIGINAL);
    let requested_id = id(InstallScope::Local);
    assert_eq!(
        prepare_update(&requested_id, None, Some(&local)).unwrap_err(),
        UpdateConflict::MissingProvenance
    );
    assert_eq!(
        prepare_update(&requested_id, Some(&receipt), None).unwrap_err(),
        UpdateConflict::MissingLocalTree
    );
    assert_eq!(
        prepare_update(&id(InstallScope::Global), Some(&receipt), Some(&local)).unwrap_err(),
        UpdateConflict::WrongInstallSlot
    );
    assert_eq!(
        prepare_update(
            &InstalledSkillId::new(InstallScope::Local, "other").unwrap(),
            Some(&receipt),
            Some(&local)
        )
        .unwrap_err(),
        UpdateConflict::WrongInstallSlot
    );

    let drifted = [
        one_file(b"edited"),
        TreeSnapshot::from_entries([]).unwrap(),
        TreeSnapshot::from_entries([file("SKILL.md", ORIGINAL), file("untracked-note", b"")])
            .unwrap(),
        TreeSnapshot::from_entries([file("SKILL.md", ORIGINAL), dir("empty-local-dir")]).unwrap(),
        TreeSnapshot::from_entries([TreeEntry::File {
            path: "SKILL.md",
            bytes: ORIGINAL,
            executable: true,
        }])
        .unwrap(),
    ];
    for tree in drifted {
        let baseline = prepare_update(&requested_id, Some(&receipt), Some(&tree)).unwrap();
        let upstream = StagedSkill::new(branch(), commit(COMMIT_A), local.clone()).unwrap();
        let UpdatePlan::Replace(plan) = baseline.plan(&upstream, UPDATE_AT) else {
            panic!("reviewed drift must support restoring the original revision");
        };
        assert_eq!(plan.expected_local_digest, tree.digest());
        assert_eq!(plan.next_record.tree_digest(), receipt.tree_digest());
    }
}

#[test]
fn floating_replacement_accounts_for_all_removals_and_preserves_original_identity() {
    let before = TreeSnapshot::from_entries([
        file("SKILL.md", ORIGINAL),
        file("ref/current.md", b"keep"),
        file("ref/legacy/deep/old.md", b"obsolete"),
        file("assets/banner.bin", &[0xff, 3]),
        dir("assets/empty"),
        file("convert-to-dir", b"old"),
        file("convert-to-file/child", b"old"),
        file("run.sh", b"unchanged bytes"),
    ])
    .unwrap();
    let after = TreeSnapshot::from_entries([
        file("SKILL.md", b"updated"),
        file("ref/current.md", b"keep"),
        file("convert-to-dir/child", b"new"),
        file("convert-to-file", b"new"),
        TreeEntry::File {
            path: "run.sh",
            bytes: b"unchanged bytes",
            executable: true,
        },
    ])
    .unwrap();
    let requested = branch();
    let slot = id(InstallScope::Local);
    let receipt = StagedSkill::new(requested.clone(), commit(COMMIT_A), before.clone())
        .unwrap()
        .initial_record(slot.clone(), INSTALLED_AT);
    let baseline = prepare_update(&slot, Some(&receipt), Some(&before)).unwrap();
    assert_eq!(baseline.selector(), requested);
    let stage = StagedSkill::new(baseline.selector(), commit(COMMIT_B), after.clone()).unwrap();
    assert_eq!(
        baseline.plan(&stage, INSTALLED_AT - 1),
        UpdatePlan::Conflict(UpdateConflict::ClockWentBackwards)
    );
    let UpdatePlan::Replace(plan) = baseline.plan(&stage, UPDATE_AT) else {
        panic!("expected replacement")
    };
    assert_eq!(plan.expected_local_digest, before.digest());
    assert_eq!(
        plan.changes.removed,
        [
            "ref/legacy/deep/old.md",
            "ref/legacy/deep",
            "ref/legacy",
            "convert-to-file/child",
            "convert-to-file",
            "convert-to-dir",
            "assets/empty",
            "assets/banner.bin",
            "assets",
        ]
    );
    assert_eq!(
        plan.changes.added,
        ["convert-to-dir", "convert-to-dir/child", "convert-to-file"]
    );
    assert_eq!(plan.changes.modified, ["SKILL.md", "run.sh"]);
    let next = plan.next_record;
    assert_eq!(next.id(), &slot);
    assert_eq!(next.requested(), &requested);
    assert_eq!(next.resolved(), &commit(COMMIT_B));
    assert_eq!(next.tree_digest(), after.digest());
    assert_eq!(next.installed_at_ms(), INSTALLED_AT);
    assert_eq!(next.updated_at_ms(), UPDATE_AT);
    assert_eq!(
        prepare_update(&slot, Some(&next), Some(&after))
            .unwrap()
            .plan(&stage, UPDATE_AT),
        UpdatePlan::Unchanged
    );
}

#[test]
fn unchanged_means_no_write_and_conflicts_do_not_depend_on_display_identity() {
    let receipt = fixture_receipt();
    let local = one_file(ORIGINAL);
    let baseline = prepare_update(receipt.id(), Some(&receipt), Some(&local)).unwrap();
    let identical = StagedSkill::new(branch(), commit(COMMIT_B), local.clone()).unwrap();
    assert_eq!(baseline.plan(&identical, UPDATE_AT), UpdatePlan::Unchanged);
    let mut other_selector = branch();
    let RequestedSelector::GitHub {
        owner, ..
    } = &mut other_selector
    else {
        unreachable!();
    };
    *owner = "different-owner".into();
    let different_origin =
        StagedSkill::new(other_selector, commit(COMMIT_A), local.clone()).unwrap();
    assert_eq!(
        baseline.plan(&different_origin, UPDATE_AT),
        UpdatePlan::Conflict(UpdateConflict::SelectorMismatch)
    );
    let changed_at_same_commit =
        StagedSkill::new(branch(), commit(COMMIT_A), one_file(b"different")).unwrap();
    assert_eq!(
        baseline.plan(&changed_at_same_commit, UPDATE_AT),
        UpdatePlan::Conflict(UpdateConflict::ResolvedContentChanged)
    );
}

#[test]
fn tag_is_pinned_to_the_original_commit_and_cannot_be_silently_retargeted() {
    let tag = github(GitHubRequest::Tag {
        name: "release/v1".into(),
    });
    let local = one_file(ORIGINAL);
    let receipt = StagedSkill::new(tag.clone(), commit(COMMIT_A), local.clone())
        .unwrap()
        .initial_record(id(InstallScope::Global), INSTALLED_AT);
    let baseline = prepare_update(receipt.id(), Some(&receipt), Some(&local)).unwrap();
    assert_eq!(receipt.requested().tracking(), UpdateTracking::Pinned);
    let locked = github(GitHubRequest::Commit {
        oid: COMMIT_A.into(),
    });
    assert_eq!(baseline.selector(), locked);
    let moved = StagedSkill::new(tag, commit(COMMIT_B), local.clone()).unwrap();
    assert_eq!(
        baseline.plan(&moved, UPDATE_AT),
        UpdatePlan::Conflict(UpdateConflict::SelectorMismatch)
    );
    let changed =
        StagedSkill::new(locked.clone(), commit(COMMIT_A), one_file(b"different")).unwrap();
    assert_eq!(
        baseline.plan(&changed, UPDATE_AT),
        UpdatePlan::Conflict(UpdateConflict::PinnedContentChanged)
    );
    let same = StagedSkill::new(locked, commit(COMMIT_A), local.clone()).unwrap();
    assert_eq!(baseline.plan(&same, UPDATE_AT), UpdatePlan::Unchanged);
    let edited = one_file(b"local edit");
    let drift = prepare_update(receipt.id(), Some(&receipt), Some(&edited)).unwrap();
    let UpdatePlan::Replace(plan) = drift.plan(&same, UPDATE_AT) else {
        panic!("restore exact pin")
    };
    assert_eq!(plan.next_record.requested(), receipt.requested());
    assert_eq!(plan.next_record.resolved(), receipt.resolved());
}

#[test]
fn package_version_pins_and_floating_sources_share_the_same_planner() {
    fn clawhub(version: PackageRequest) -> RequestedSelector {
        RequestedSelector::ClawHub {
            owner: "example".into(),
            slug: "notes".into(),
            version,
        }
    }
    fn version(value: &str) -> ResolvedRevision {
        ResolvedRevision::ClawHub {
            version: value.into(),
        }
    }
    let local = one_file(ORIGINAL);
    let new_tree = one_file(b"different");
    let pin = clawhub(PackageRequest::Exact {
        version: "1.2.3-beta.4+build.09".into(),
    });
    let initial =
        StagedSkill::new(pin.clone(), version("1.2.3-beta.4+build.09"), local.clone()).unwrap();
    let receipt = initial.initial_record(id(InstallScope::Global), INSTALLED_AT);
    assert_eq!(
        serde_json::to_value(&receipt).unwrap()["requested"]["kind"],
        "clawhub"
    );
    assert_eq!(
        prepare_update(receipt.id(), Some(&receipt), Some(&local))
            .unwrap()
            .selector(),
        pin
    );
    assert_eq!(
        StagedSkill::new(pin, version("1.2.4"), new_tree.clone()),
        Err(StageError::Provenance(ProvenanceError::InvalidResolution))
    );

    let latest = clawhub(PackageRequest::Latest {});
    let embedded = RequestedSelector::Embedded {
        source_id: "refact-starter-skills".into(),
        item_id: "notes".into(),
    };
    for (requested, old, new) in [
        (latest, version("1.2.3"), version("1.2.4")),
        (
            embedded,
            ResolvedRevision::Embedded {
                bundle_digest: Sha256Digest::from_bytes([1; 32]),
            },
            ResolvedRevision::Embedded {
                bundle_digest: Sha256Digest::from_bytes([2; 32]),
            },
        ),
    ] {
        let receipt = StagedSkill::new(requested.clone(), old, local.clone())
            .unwrap()
            .initial_record(id(InstallScope::Global), INSTALLED_AT);
        let staged = StagedSkill::new(requested, new, new_tree.clone()).unwrap();
        assert!(matches!(
            prepare_update(receipt.id(), Some(&receipt), Some(&local))
                .unwrap()
                .plan(&staged, UPDATE_AT),
            UpdatePlan::Replace(_)
        ));
    }
}

#[test]
fn snapshot_order_is_canonical_and_ambiguous_or_unsafe_paths_are_rejected() {
    let file = file("dir/companion", b"\0\xff");
    let inferred = TreeSnapshot::from_entries([file]).unwrap();
    let explicit = TreeSnapshot::from_entries([file, dir("dir")]).unwrap();
    let reordered = TreeSnapshot::from_entries([dir("dir"), file]).unwrap();
    assert_eq!(inferred, explicit);
    assert_eq!(explicit, reordered);
    assert_ne!(
        inferred.digest(),
        TreeSnapshot::from_entries([file, dir("empty")])
            .unwrap()
            .digest()
    );
    for invalid in [
        "",
        "../foo",
        "a/./b",
        "/root",
        "a//b",
        "a\\b",
        "bad/",
        "C:/file",
        "NUL.txt",
        "trailing. ",
        "a\0b",
    ] {
        assert_eq!(
            TreeSnapshot::from_entries([dir(invalid)]),
            Err(TreeError::InvalidPath),
            "{invalid:?}"
        );
    }
    assert_eq!(
        TreeSnapshot::from_entries([file, file]),
        Err(TreeError::DuplicatePath)
    );
    assert_eq!(
        TreeSnapshot::from_entries([
            file,
            TreeEntry::File {
                path: "dir",
                bytes: b"",
                executable: false
            }
        ]),
        Err(TreeError::FileIsParent)
    );
    assert_eq!(
        TreeSnapshot::from_entries([file, dir("DIR")]),
        Err(TreeError::CaseCollision)
    );
}
