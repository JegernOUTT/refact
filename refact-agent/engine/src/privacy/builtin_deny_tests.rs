use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use refact_exec::{ObservationStatus, ObservedAccess};
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::ChatMessage;
use crate::global_context::GlobalContext;
use crate::privacy::records::{
    apply_shell_observation, new_derived_privacy_zones, provider_destination,
    shell_observation_needed_for_session, shell_observation_reason_for_session, ShellReadDecision,
};
use crate::tools::tools_description::Tool;
use crate::worktrees::types::WorktreeMeta;

const UPLOAD_MARKER: &str = "UPLOAD-SECRET-5d1f77";
const DOWNLOAD_MARKER: &str = "DOWNLOAD-SECRET-c03a91";
const META_MARKER: &str = "META-SECRET-77e0b2";
const CONTROL_MARKER: &str = "CONTROL-VISIBLE-2b7e44";
const UPLOAD_ID: &str = "up_9d3e5c0a";
const UPLOAD_NAME: &str = "meeting-notes-4821.txt";
const DOWNLOAD_ID: &str = "dl_7c2e91ab";
const CONTROL_NAME: &str = "home-8841.txt";

struct Layout {
    profile: PathBuf,
    upload: PathBuf,
    download: PathBuf,
    meta: PathBuf,
    control: PathBuf,
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn layout_under(base: &Path) -> Layout {
    let profile = base
        .join("project_browser_profiles")
        .join("1a2b3c4d5e6f7a8b");
    let runtime_artifacts = profile.join("artifacts").join("rt-1");
    let downloads = profile.join("refact-shell").join("downloads").join("rt-1");
    let layout = Layout {
        upload: runtime_artifacts
            .join("uploads")
            .join(UPLOAD_ID)
            .join("0")
            .join(UPLOAD_NAME),
        download: downloads.join(DOWNLOAD_ID),
        meta: downloads.join(format!("{DOWNLOAD_ID}.json")),
        control: runtime_artifacts.join("screenshots").join(CONTROL_NAME),
        profile,
    };
    write(&layout.upload, &format!("alpha\n{UPLOAD_MARKER}\nomega\n"));
    write(
        &layout.download,
        &format!("alpha\n{DOWNLOAD_MARKER}\nomega\n"),
    );
    write(&layout.meta, &format!("alpha\n{META_MARKER}\nomega\n"));
    write(
        &layout.control,
        &format!("alpha\n{CONTROL_MARKER}\nomega\n"),
    );
    layout
}

fn private_files(layout: &Layout) -> [(&PathBuf, &'static str); 3] {
    [
        (&layout.upload, UPLOAD_MARKER),
        (&layout.download, DOWNLOAD_MARKER),
        (&layout.meta, META_MARKER),
    ]
}

fn assert_hides_private_files(output: &str) {
    for forbidden in [
        UPLOAD_MARKER,
        DOWNLOAD_MARKER,
        META_MARKER,
        UPLOAD_NAME,
        DOWNLOAD_ID,
        UPLOAD_ID,
    ] {
        assert!(
            !output.contains(forbidden),
            "{forbidden} leaked into: {output}"
        );
    }
}

async fn privacy_free_gcx() -> Arc<GlobalContext> {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.privacy_settings.write().unwrap() = Arc::new(crate::privacy::PrivacySettings {
        privacy_rules: crate::privacy::FilePrivacySettings {
            only_send_to_servers_I_control: vec![],
            blocked: vec![],
        },
        loaded_ts: u64::MAX / 2,
    });
    gcx
}

async fn context(
    gcx: Arc<GlobalContext>,
    worktree: Option<WorktreeMeta>,
) -> Arc<AMutex<AtCommandsContext>> {
    Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            crate::app_state::AppState::from_gcx(gcx).await,
            4096,
            20,
            false,
            vec![],
            "builtin-deny".to_string(),
            None,
            "model".to_string(),
            None,
            worktree,
        )
        .await,
    ))
}

async fn invoke(tool: &mut dyn Tool, ccx: &Arc<AMutex<AtCommandsContext>>, args: Value) -> String {
    let args: HashMap<String, Value> = serde_json::from_value(args).unwrap();
    match tool
        .tool_execute(ccx.clone(), &"builtin-deny-call".to_string(), &args)
        .await
    {
        Ok((_, results)) => format!("{results:?}"),
        Err(error) => error,
    }
}

struct Legacy {
    _dir: tempfile::TempDir,
    gcx: Arc<GlobalContext>,
    root: PathBuf,
    layout: Layout,
    ccx: Arc<AMutex<AtCommandsContext>>,
}

async fn legacy() -> Legacy {
    let dir = tempfile::Builder::new()
        .prefix("refact-builtin-deny-")
        .tempdir()
        .unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("lib.rs"), "fn visible() {}\n").unwrap();
    let layout = layout_under(&root.join("appdata"));
    let gcx = privacy_free_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
    *gcx.documents_state.workspace_files.lock().unwrap() = vec![
        root.join("lib.rs"),
        layout.upload.clone(),
        layout.download.clone(),
        layout.meta.clone(),
        layout.control.clone(),
    ];
    let ccx = context(gcx.clone(), None).await;
    Legacy {
        _dir: dir,
        gcx,
        root,
        layout,
        ccx,
    }
}

struct Scoped {
    _dir: tempfile::TempDir,
    outside: Layout,
    ccx: Arc<AMutex<AtCommandsContext>>,
}

async fn scoped() -> Scoped {
    let dir = tempfile::Builder::new()
        .prefix("refact-builtin-deny-scoped-")
        .tempdir()
        .unwrap();
    let base = dunce::canonicalize(dir.path()).unwrap();
    let root = base
        .join(".cache")
        .join("refact")
        .join("worktrees")
        .join("wt")
        .join("proj");
    let source = base.join("source");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(root.join("lib.rs"), "fn visible() {}\n").unwrap();
    let root = dunce::simplified(&std::fs::canonicalize(root).unwrap()).to_path_buf();
    let source = dunce::simplified(&std::fs::canonicalize(source).unwrap()).to_path_buf();
    let gcx = privacy_free_gcx().await;
    let cache = dunce::canonicalize(&gcx.cache_dir).unwrap();
    let outside = layout_under(&cache);
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
    let worktree = WorktreeMeta {
        id: "wt-builtin-deny".to_string(),
        kind: "chat".to_string(),
        root,
        source_workspace_root: source.clone(),
        repo_root: source,
        branch: Some("feature".to_string()),
        base_branch: Some("main".to_string()),
        base_commit: Some("base".to_string()),
        task_id: None,
        card_id: None,
        agent_id: None,
        enforce: true,
    };
    let ccx = context(gcx, Some(worktree)).await;
    Scoped {
        _dir: dir,
        outside,
        ccx,
    }
}

fn cat() -> crate::tools::tool_cat::ToolCat {
    crate::tools::tool_cat::ToolCat {
        config_path: String::new(),
    }
}

fn tree() -> crate::tools::tool_tree::ToolTree {
    crate::tools::tool_tree::ToolTree {
        config_path: String::new(),
    }
}

fn glob() -> crate::tools::tool_glob::ToolGlob {
    crate::tools::tool_glob::ToolGlob {
        config_path: String::new(),
    }
}

fn search() -> crate::tools::tool_regex_search::ToolRegexSearch {
    crate::tools::tool_regex_search::ToolRegexSearch {
        config_path: String::new(),
    }
}

#[tokio::test]
async fn legacy_read_tools_never_return_the_users_private_browser_files() {
    let world = legacy().await;
    let layout = &world.layout;

    let control = invoke(&mut cat(), &world.ccx, json!({"paths": layout.control})).await;
    assert!(control.contains(CONTROL_MARKER), "{control}");
    for (private, marker) in private_files(layout) {
        let output = invoke(&mut cat(), &world.ccx, json!({"paths": private})).await;
        assert!(!output.contains(marker), "{output}");
    }
    let output = invoke(&mut cat(), &world.ccx, json!({"paths": layout.profile})).await;
    assert_hides_private_files(&output);

    let output = invoke(&mut tree(), &world.ccx, json!({"path": world.root})).await;
    assert!(output.contains(CONTROL_NAME), "{output}");
    assert_hides_private_files(&output);

    let output = invoke(
        &mut glob(),
        &world.ccx,
        json!({"pattern": "**/project_browser_profiles/**", "path": "workspace"}),
    )
    .await;
    assert!(output.contains(CONTROL_NAME), "{output}");
    assert_hides_private_files(&output);

    let output = invoke(
        &mut search(),
        &world.ccx,
        json!({"pattern": "SECRET|VISIBLE", "scope": "workspace", "context_lines": 0}),
    )
    .await;
    assert!(output.contains(CONTROL_MARKER), "{output}");
    assert_hides_private_files(&output);
}

#[tokio::test]
async fn scoped_read_tools_never_return_cache_files_outside_the_worktree() {
    let world = scoped().await;
    let layout = &world.outside;
    let profile = layout.profile.to_string_lossy().into_owned();

    let control = invoke(&mut cat(), &world.ccx, json!({"paths": layout.control})).await;
    assert!(control.contains(CONTROL_MARKER), "{control}");
    for (private, marker) in private_files(layout) {
        let output = invoke(&mut cat(), &world.ccx, json!({"paths": private})).await;
        assert!(!output.contains(marker), "{output}");
    }
    let output = invoke(&mut cat(), &world.ccx, json!({"paths": layout.profile})).await;
    assert_hides_private_files(&output);

    let output = invoke(&mut tree(), &world.ccx, json!({"path": layout.profile})).await;
    assert!(output.contains(CONTROL_NAME), "{output}");
    assert_hides_private_files(&output);

    let output = invoke(
        &mut glob(),
        &world.ccx,
        json!({"pattern": "**/*", "path": format!("{profile}/")}),
    )
    .await;
    assert!(output.contains(CONTROL_NAME), "{output}");
    assert_hides_private_files(&output);

    let output = invoke(
        &mut search(),
        &world.ccx,
        json!({"pattern": "SECRET|VISIBLE", "scope": format!("{profile}/"), "context_lines": 0}),
    )
    .await;
    assert!(output.contains(CONTROL_MARKER), "{output}");
    assert_hides_private_files(&output);

    for (private, marker) in private_files(layout) {
        let output = invoke(
            &mut search(),
            &world.ccx,
            json!({"pattern": "SECRET", "scope": private, "context_lines": 0}),
        )
        .await;
        assert!(!output.contains(marker), "{output}");
    }
}

#[tokio::test]
async fn edit_tools_cannot_read_change_create_or_remove_the_users_private_browser_files() {
    use crate::tools::file_edit::{
        tool_apply_patch::ToolApplyPatch, tool_create_textdoc::ToolCreateTextDoc,
        tool_update_textdoc::ToolUpdateTextDoc,
        tool_update_textdoc_by_lines::ToolUpdateTextDocByLines,
        tool_update_textdoc_regex::ToolUpdateTextDocRegex,
    };
    let world = legacy().await;
    let layout = &world.layout;
    let mut update = ToolUpdateTextDoc {
        config_path: String::new(),
    };
    let mut regex = ToolUpdateTextDocRegex {
        config_path: String::new(),
    };
    let mut by_lines = ToolUpdateTextDocByLines {
        config_path: String::new(),
    };
    let mut create = ToolCreateTextDoc {
        config_path: String::new(),
    };
    let mut patch = ToolApplyPatch {
        config_path: String::new(),
    };
    let mut rm = crate::tools::tool_rm::ToolRm {
        config_path: String::new(),
    };
    let mut mv = crate::tools::tool_mv::ToolMv {
        config_path: String::new(),
    };

    invoke(
        &mut update,
        &world.ccx,
        json!({"path": layout.control, "old_str": CONTROL_MARKER, "replacement": "CONTROL-EDITED"}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&layout.control).unwrap(),
        "alpha\nCONTROL-EDITED\nomega\n",
        "the same tool must edit an ordinary file next to the private ones"
    );
    let planted_control = layout.control.with_file_name("planted.txt");
    invoke(
        &mut create,
        &world.ccx,
        json!({"path": planted_control, "content": "planted\n"}),
    )
    .await;
    assert!(planted_control.is_file());

    for (private, marker) in private_files(layout) {
        let before = std::fs::read_to_string(private).unwrap();

        let output = invoke(
            &mut update,
            &world.ccx,
            json!({"path": private, "old_str": "NO-SUCH-TEXT", "replacement": "x"}),
        )
        .await;
        assert!(!output.contains(marker), "{output}");
        invoke(
            &mut update,
            &world.ccx,
            json!({"path": private, "old_str": marker, "replacement": "TAMPERED"}),
        )
        .await;
        invoke(
            &mut regex,
            &world.ccx,
            json!({"path": private, "pattern": marker, "replacement": "TAMPERED"}),
        )
        .await;
        invoke(
            &mut by_lines,
            &world.ccx,
            json!({"path": private, "ranges": "2", "content": "TAMPERED"}),
        )
        .await;
        invoke(
            &mut create,
            &world.ccx,
            json!({"path": private, "content": "TAMPERED\n"}),
        )
        .await;
        let hunk = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n alpha\n-{marker}\n+TAMPERED\n omega\n*** End Patch",
            private.display()
        );
        invoke(&mut patch, &world.ccx, json!({"patch": hunk})).await;
        let delete = format!(
            "*** Begin Patch\n*** Delete File: {}\n*** End Patch",
            private.display()
        );
        invoke(&mut patch, &world.ccx, json!({"patch": delete})).await;
        invoke(&mut rm, &world.ccx, json!({"path": private})).await;
        let stolen = world.root.join("stolen.txt");
        invoke(
            &mut mv,
            &world.ccx,
            json!({"source": private, "destination": stolen}),
        )
        .await;

        assert_eq!(
            std::fs::read_to_string(private).unwrap(),
            before,
            "{} was changed or removed",
            private.display()
        );
        assert!(!stolen.exists(), "{} was moved out", private.display());
    }

    let private_dir = layout.upload.parent().unwrap();
    let planted = private_dir.join("planted.txt");
    invoke(
        &mut create,
        &world.ccx,
        json!({"path": planted, "content": "planted\n"}),
    )
    .await;
    let planted_patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+planted\n*** End Patch",
        private_dir.join("planted-by-patch.txt").display()
    );
    invoke(&mut patch, &world.ccx, json!({"patch": planted_patch})).await;
    let into_downloads = layout.download.with_file_name("moved-in.txt");
    invoke(
        &mut mv,
        &world.ccx,
        json!({"source": planted_control, "destination": into_downloads}),
    )
    .await;
    assert!(!planted.exists());
    assert!(!private_dir.join("planted-by-patch.txt").exists());
    assert!(!into_downloads.exists());
    assert!(
        planted_control.is_file(),
        "the source of a refused move stays"
    );
}

#[tokio::test]
async fn shell_observation_is_needed_exactly_while_the_users_files_exist() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let destination = provider_destination("model");
    let derived = new_derived_privacy_zones();
    let cache = dunce::canonicalize(&gcx.cache_dir).unwrap();
    assert!(!shell_observation_needed_for_session(
        &gcx,
        &destination,
        &derived
    ));

    let layout = layout_under(&cache);
    refact_privacy::builtin::user_files_changed();
    let reason = shell_observation_reason_for_session(&gcx, &destination, &derived);
    assert!(reason.needed());
    assert_eq!(reason.private_user_files, 1);
    assert_eq!(reason.blocked_patterns, 0);
    assert_eq!(reason.guarded_zones, 0);
    assert_eq!(reason.derived_labels, 0);

    std::fs::remove_dir_all(
        layout
            .upload
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap(),
    )
    .unwrap();
    refact_privacy::builtin::user_files_changed();
    assert!(
        shell_observation_needed_for_session(&gcx, &destination, &derived),
        "a retained download is still on disk"
    );

    std::fs::remove_file(&layout.download).unwrap();
    std::fs::remove_file(&layout.meta).unwrap();
    refact_privacy::builtin::user_files_changed();
    assert!(
        !shell_observation_needed_for_session(&gcx, &destination, &derived),
        "no private file is left; the agent's own artifacts do not count"
    );
    assert!(layout.control.is_file());
}

#[tokio::test]
async fn a_shell_read_of_a_private_file_is_denied_whatever_the_policy_says() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let cache = dunce::canonicalize(&gcx.cache_dir).unwrap();
    let layout = layout_under(&cache);
    let destination = provider_destination("model");
    let derived = new_derived_privacy_zones();

    for (private, marker) in private_files(&layout) {
        let mut message = ChatMessage::new("tool".to_string(), marker.to_string());
        let error = apply_shell_observation(
            &gcx,
            "cat private",
            &layout.profile,
            &destination,
            ObservationStatus::Observed(ObservedAccess {
                reads: vec![private.clone()],
                writes: Vec::new(),
            }),
            &derived,
            &mut message,
        )
        .await
        .unwrap_err();
        assert!(
            error.starts_with("Denied by user privacy policy"),
            "{error}"
        );
        assert!(error.contains("zone \"blocked\""), "{error}");
        assert!(!error.contains(marker), "{error}");
    }

    let mut message = ChatMessage::new("tool".to_string(), CONTROL_MARKER.to_string());
    let decision = apply_shell_observation(
        &gcx,
        "cat control",
        &layout.profile,
        &destination,
        ObservationStatus::Observed(ObservedAccess {
            reads: vec![layout.control.clone()],
            writes: Vec::new(),
        }),
        &derived,
        &mut message,
    )
    .await
    .unwrap();
    assert_eq!(decision, ShellReadDecision::Pass);
    assert_eq!(message.content.content_text_only(), CONTROL_MARKER);
}

#[tokio::test]
async fn the_at_file_command_refuses_the_private_files_but_reads_their_neighbours() {
    use crate::at_commands::at_commands::AtCommand;
    use crate::at_commands::at_file::AtFile;
    use crate::at_commands::execute_at::AtCommandMember;

    let world = scoped().await;
    let layout = &world.outside;
    let at_file = AtFile::new();
    let mut outputs = Vec::new();
    for path in [
        &layout.control,
        &layout.upload,
        &layout.download,
        &layout.meta,
    ] {
        let mut command = AtCommandMember::new("cmd".to_string(), "@file".to_string(), 1, 6);
        let mut arguments = vec![AtCommandMember::new(
            "arg".to_string(),
            path.to_string_lossy().into_owned(),
            7,
            10,
        )];
        outputs.push(
            match at_file
                .at_execute(world.ccx.clone(), &mut command, &mut arguments)
                .await
            {
                Ok((results, replacement)) => format!("{results:?} {replacement}"),
                Err(error) => error,
            },
        );
    }

    assert!(
        outputs[0].contains("ContextFile(") && outputs[0].contains(CONTROL_NAME),
        "{}",
        outputs[0]
    );
    for (output, marker) in [
        (&outputs[1], UPLOAD_MARKER),
        (&outputs[2], DOWNLOAD_MARKER),
        (&outputs[3], META_MARKER),
    ] {
        assert!(!output.contains("ContextFile("), "{output}");
        assert!(!output.contains(marker), "{output}");
    }
}

#[tokio::test]
async fn read_admission_upload_validation_and_model_context_refuse_the_private_files() {
    let world = legacy().await;
    let gcx = world.gcx.clone();
    let layout = &world.layout;

    let snapshot = crate::privacy::classification_cache::snapshot(&gcx).unwrap();
    for (private, _) in private_files(layout) {
        let zone = snapshot.classify_for_read_admission(&gcx, private);
        assert!(
            zone.name == "blocked" || zone.send_to.is_empty(),
            "{} would be listed to a python script",
            private.display()
        );
    }
    let zone = snapshot.classify_for_read_admission(&gcx, &layout.control);
    assert!(zone.name != "blocked" && !zone.send_to.is_empty());
    snapshot.finish(&gcx).unwrap();

    for (private, _) in private_files(layout) {
        assert!(
            crate::files_in_workspace::check_file_privacy_for_send(gcx.clone(), private)
                .await
                .is_err(),
            "{} could be uploaded by the browser tool",
            private.display()
        );
        assert!(
            crate::files_in_workspace::check_file_privacy_for_model_context(gcx.clone(), private)
                .await
                .is_err(),
            "{} could enter the model context",
            private.display()
        );
        assert!(
            crate::files_in_workspace::get_file_text_from_memory_or_disk_for_model_context(
                gcx.clone(),
                private
            )
            .await
            .is_err(),
            "{} could be read for the model",
            private.display()
        );
    }
    crate::files_in_workspace::check_file_privacy_for_send(gcx.clone(), &layout.control)
        .await
        .unwrap();
    let text = crate::files_in_workspace::get_file_text_from_memory_or_disk_for_model_context(
        gcx.clone(),
        &layout.control,
    )
    .await
    .unwrap();
    assert!(text.contains(CONTROL_MARKER), "{text}");
}

#[tokio::test]
async fn the_browser_shells_real_profile_layout_is_private_and_turns_observation_on() {
    use crate::integrations::browser_runtime::project_browser::ProjectBrowserScope;
    use refact_browser::shell::downloads::{downloads_root, incoming_root, staging_root};
    use refact_privacy::builtin::{is_private_path, user_files_changed, user_files_present};

    let gcx = crate::global_context::tests::make_test_gcx().await;
    let cache = dunce::canonicalize(&gcx.cache_dir).unwrap();
    let project = tempfile::tempdir().unwrap();
    let profile = ProjectBrowserScope::from_source_root(project.path())
        .unwrap()
        .profile_dir(&cache);
    let staged_dir = staging_root(&profile, "rt-real");
    let retained_dir = downloads_root(&profile).join("rt-real");
    let incoming_dir = incoming_root(&profile, "rt-real");
    let staged = staged_dir.join("up_1").join("0").join("a.txt");
    let retained = retained_dir.join("dl_1");
    let incoming = incoming_dir.join("guid.crdownload");

    for path in [&staged, &retained, &incoming] {
        assert!(is_private_path(path), "{}", path.display());
    }
    let agent_download = profile.join("downloads").join("rt-real").join("guid");
    let agent_artifact = profile
        .join("artifacts")
        .join("rt-real")
        .join("screenshots")
        .join("a.png");
    for path in [&agent_download, &agent_artifact] {
        assert!(!is_private_path(path), "{}", path.display());
    }

    user_files_changed();
    assert!(!user_files_present(&cache));
    for (path, cleanup) in [
        (&staged, &staged_dir),
        (&retained, &retained),
        (&incoming, &incoming),
    ] {
        write(path, "x");
        user_files_changed();
        assert!(user_files_present(&cache), "{}", path.display());
        if cleanup.is_dir() {
            std::fs::remove_dir_all(cleanup).unwrap();
        } else {
            std::fs::remove_file(cleanup).unwrap();
        }
        user_files_changed();
        assert!(!user_files_present(&cache), "{}", path.display());
    }

    write(&agent_download, "x");
    write(&agent_artifact, "x");
    user_files_changed();
    assert!(!user_files_present(&cache));
}
