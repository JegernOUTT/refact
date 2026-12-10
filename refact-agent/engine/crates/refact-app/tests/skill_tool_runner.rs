//! Exercise the actual engine inventory/runner and its self-exec worker, without native tool registration.
#![cfg(unix)]

#[path = "../../../src/python_tool/skill_tools/error.rs"]
mod error;
#[path = "../../../src/python_tool/skill_tools/inventory.rs"]
mod inventory;
#[path = "../../refact-python-tool/src/python_tool/skill_tools/runner.rs"]
mod runner;

use error::SkillToolError;
use inventory::{ActiveSkillRevision, AuthorizedSkillTools, SkillToolGrant};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

const ID: &str = "vendor:library/fiction/echo@v1";
const SOURCE: &str = "{'title': ARGS['title']}\n";
const SKILL: &[u8] = b"---\nname: library\ndescription: A fictional library.\n---\n";

struct Fixture {
    _dir: tempfile::TempDir,
    grant: SkillToolGrant,
    lifetime: CancellationToken,
}

impl Fixture {
    fn new(source: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("library");
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::write(root.join("SKILL.md"), SKILL).unwrap();
        fs::write(root.join("scripts/echo.py"), source).unwrap();
        let mut fixture = Self {
            _dir: dir,
            grant: SkillToolGrant {
                active: ActiveSkillRevision {
                    chat_id: "chat".into(),
                    checkout: None,
                    skill_id: "vendor:library".into(),
                    canonical_root: root,
                    skill_sha256: Sha256::digest(SKILL).into(),
                },
                manifest_sha256: [0; 32],
                entrypoints: [(
                    "scripts/echo.py".into(),
                    Sha256::digest(source.as_bytes()).into(),
                )]
                .into(),
            },
            lifetime: CancellationToken::new(),
        };
        fixture.manifest(10_000, 256, 128, true);
        fixture
    }

    fn manifest(&mut self, timeout: u32, input: u32, output: u32, check_output: bool) {
        let schema = json!({"type":"object", "additionalProperties":false,
            "required":["title"], "properties":{"title":{"type":"string"}}});
        let mut tool = json!({"id":"fiction/echo@v1", "description":"Echo a fictional title.",
            "entrypoint":"scripts/echo.py", "input_schema":schema,
            "limits":{"timeout_ms":timeout,"max_input_bytes":input,"max_output_bytes":output}});
        if check_output {
            tool["output_schema"] = schema;
        }
        self.write_manifest(json!({"schema_version":1,"tools":[tool]}));
    }

    fn write_manifest(&mut self, value: Value) {
        let bytes = serde_json::to_vec(&value).unwrap();
        fs::write(
            self.grant
                .active
                .canonical_root
                .join(inventory::MANIFEST_FILE),
            &bytes,
        )
        .unwrap();
        self.grant.manifest_sha256 = Sha256::digest(&bytes).into();
    }

    async fn bind(&self) -> Result<AuthorizedSkillTools, SkillToolError> {
        AuthorizedSkillTools::bind(
            self.grant.active.clone(),
            self.grant.clone(),
            self.lifetime.clone(),
        )
        .await
    }
}

fn engine_program() -> Result<PathBuf, SkillToolError> {
    Ok(PathBuf::from(env!("CARGO_BIN_EXE_refact-lsp")))
}

#[test]
fn source_errors_show_their_detail_verbatim() {
    assert_eq!(
        SkillToolError::Source("the skill source changed".into()).to_string(),
        "the skill source changed"
    );
}

#[tokio::test]
async fn verified_inventory_is_qualified_and_revocable() {
    let fixture = Fixture::new(SOURCE);
    let snapshot = fixture.bind().await.unwrap();
    assert_eq!(snapshot.active, fixture.grant.active);
    assert_eq!(snapshot.manifest_revision(), fixture.grant.manifest_sha256);
    assert_eq!(snapshot.paths().len(), 3);
    assert_eq!(
        snapshot.inventory().map(|(id, _)| id).collect::<Vec<_>>(),
        [ID]
    );
    assert!(matches!(
        snapshot.resolve("fiction/echo@v1"),
        Err(SkillToolError::UnknownTool)
    ));
    assert!(matches!(
        snapshot.resolve("vendor:library/fiction/echo@v2"),
        Err(SkillToolError::UnknownTool)
    ));
    let mut wrong = fixture.grant.active.clone();
    wrong.chat_id = "elsewhere".into();
    assert!(matches!(
        AuthorizedSkillTools::bind(wrong, fixture.grant.clone(), fixture.lifetime.clone()).await,
        Err(SkillToolError::Unverified)
    ));
    fixture.lifetime.cancel();
    assert_eq!(snapshot.inventory().count(), 0);
    assert!(matches!(snapshot.resolve(ID), Err(SkillToolError::Stale)));
}

#[tokio::test]
async fn rejects_modified_skill_manifest_and_unpinned_source() {
    for file in ["SKILL.md", inventory::MANIFEST_FILE, "scripts/echo.py"] {
        let fixture = Fixture::new(SOURCE);
        fs::write(fixture.grant.active.canonical_root.join(file), b"changed").unwrap();
        assert!(
            matches!(fixture.bind().await, Err(SkillToolError::Unverified)),
            "{file}"
        );
    }
    let mut fixture = Fixture::new(SOURCE);
    fixture.grant.entrypoints.clear();
    assert!(matches!(
        fixture.bind().await,
        Err(SkillToolError::Unverified)
    ));
    fixture.write_manifest(json!({"schema_version":1,"tools":[{"bad":false}]}));
    assert!(matches!(
        fixture.bind().await,
        Err(SkillToolError::Manifest(_))
    ));
}

#[tokio::test]
async fn rejects_symlinked_root_parent_and_entrypoint_and_non_files() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new(SOURCE);
    let root = &fixture.grant.active.canonical_root;
    let outside = root.parent().unwrap().join("outside.py");
    fs::write(&outside, SOURCE).unwrap();
    let script = root.join("scripts/echo.py");
    fs::remove_file(&script).unwrap();
    symlink(outside, &script).unwrap();
    assert!(matches!(
        fixture.bind().await,
        Err(SkillToolError::Entrypoint(_))
    ));
    fs::remove_file(&script).unwrap();
    fs::create_dir(&script).unwrap();
    assert!(matches!(
        fixture.bind().await,
        Err(SkillToolError::Entrypoint(_))
    ));
    fs::remove_dir(&script).unwrap();
    fs::write(&script, SOURCE).unwrap();
    let scripts = root.join("scripts");
    fs::rename(&scripts, root.join("moved")).unwrap();
    symlink(root.join("moved"), &scripts).unwrap();
    assert!(matches!(
        fixture.bind().await,
        Err(SkillToolError::Entrypoint(_))
    ));
    // Preserve the exact bytes at the old spelling, but through a symlinked skill root.
    let moved = root.with_file_name("moved-library");
    fs::rename(root, &moved).unwrap();
    symlink(moved, root).unwrap();
    assert!(matches!(
        fixture.bind().await,
        Err(SkillToolError::Unverified)
    ));
}

#[tokio::test]
async fn no_worker_on_denial_stale_approval_or_invalid_arguments() {
    let fixture = Fixture::new(SOURCE);
    let bound = fixture.bind().await.unwrap();
    let never = || panic!("no worker should be spawned");
    let cancel = CancellationToken::new();
    for bad in [
        json!({}),
        json!({"title":1}),
        json!({"title":"a","unexpected":null}),
    ] {
        assert!(matches!(
            runner::prepare(&bound, ID, bad),
            Err(SkillToolError::InputSchema)
        ));
    }
    assert!(matches!(
        runner::prepare(&bound, ID, json!({"title":"a".repeat(256)})),
        Err(SkillToolError::InputLimit)
    ));
    let prepare = || runner::prepare(&bound, ID, json!({"title":"fiction"})).unwrap();
    let denied = prepare()
        .run(
            async { Err::<(), _>(SkillToolError::Denied("fixture denied".into())) },
            never,
            &cancel,
            1024,
        )
        .await;
    assert!(matches!(denied, Err(SkillToolError::Denied(_))));
    let stale = prepare()
        .run(
            async {
                fs::write(
                    fixture.grant.active.canonical_root.join("scripts/echo.py"),
                    "None",
                )
                .unwrap();
                Ok(())
            },
            never,
            &cancel,
            1024,
        )
        .await;
    assert!(matches!(stale, Err(SkillToolError::Unverified)));
}

#[tokio::test]
async fn invokes_typed_fixture_and_checks_return_contracts() {
    let fixture = Fixture::new(SOURCE);
    let bound = fixture.bind().await.unwrap();
    // Deliberately contains code-looking punctuation, quotes and control characters.
    let args = json!({"title":"D'Artagnan; $(fiction)\n\0"});
    let prepared = runner::prepare(&bound, ID, args.clone()).unwrap();
    assert_eq!(prepared.args(), &args);
    assert_eq!(prepared.entrypoint(), "scripts/echo.py");
    assert_eq!(
        bound.entrypoint_revision(prepared.entrypoint()),
        fixture.grant.entrypoints["scripts/echo.py"]
    );
    let output = prepared
        .run(
            async { Ok(()) },
            engine_program,
            &CancellationToken::new(),
            1024,
        )
        .await
        .unwrap();
    assert_eq!(output, args);

    for (code, expected) in [
        ("{'title': 42}", "schema"),
        ("{'title': 'x' * 1024}", "output"),
        ("print('not permitted')\n{'title': 'a'}", "output"),
        ("{1: 'non-string key'}", "json"),
        ("import os\nos.getenv('PATH')", "host"),
        ("Path('/').exists()", "host"),
    ] {
        let fixture = Fixture::new(code);
        let bound = fixture.bind().await.unwrap();
        let error = runner::prepare(&bound, ID, args.clone())
            .unwrap()
            .run(
                async { Ok(()) },
                engine_program,
                &CancellationToken::new(),
                1024,
            )
            .await
            .unwrap_err();
        assert_eq!(
            match error {
                SkillToolError::OutputSchema => "schema",
                SkillToolError::OutputLimit => "output",
                SkillToolError::NonJson => "json",
                SkillToolError::Denied(_) => "host",
                other => panic!("unexpected error: {other:?}"),
            },
            expected,
            "{code}"
        );
    }
    let mut fixture = Fixture::new("[ARGS['title'], None]");
    fixture.manifest(10_000, 256, 128, false);
    let bound = fixture.bind().await.unwrap();
    let output = runner::prepare(&bound, ID, args)
        .unwrap()
        .run(
            async { Ok(()) },
            engine_program,
            &CancellationToken::new(),
            1024,
        )
        .await
        .unwrap();
    assert_eq!(output, json!(["D'Artagnan; $(fiction)\n\0", null]));
}

#[tokio::test]
async fn timeout_and_active_cancellation_end_a_worker() {
    let mut fixture = Fixture::new("while True:\n    pass");
    fixture.manifest(150, 256, 128, true);
    let bound = fixture.bind().await.unwrap();
    let timed = runner::prepare(&bound, ID, json!({"title":"a"}))
        .unwrap()
        .run(
            async { Ok(()) },
            engine_program,
            &CancellationToken::new(),
            1024,
        )
        .await;
    assert!(matches!(timed, Err(SkillToolError::Timeout)), "{timed:?}");

    fixture.manifest(10_000, 256, 128, true);
    let bound = fixture.bind().await.unwrap();
    let cancel = CancellationToken::new();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let cancel_worker = async {
        rx.await.unwrap();
        cancel.cancel();
    };
    let run = runner::prepare(&bound, ID, json!({"title":"a"}))
        .unwrap()
        .run(
            async { Ok(()) },
            || {
                tx.send(()).unwrap();
                engine_program()
            },
            &cancel,
            1024,
        );
    let (_, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(cancel_worker, run)
    })
    .await
    .unwrap();
    assert!(
        matches!(result, Err(SkillToolError::Cancelled)),
        "{result:?}"
    );
}
