use std::{fs, path::Path, time::Duration};

use refact_chat_api::{PythonApprovalDecisionKind as Decision, SkillActivationOrigin};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::inventory::{ActiveSkillRevision, SkillToolGrant};
use crate::{
    app_state::AppState,
    ext::{config_dirs::get_skill_roots, skill_activation},
    tools::tool_python::tests::{call, execute, fixture, with_tools},
};

const CHAT: &str = "python-test";
const A: &str = "library-a/fiction/echo@v1";
const B: &str = "library-b/fiction/echo@v1";

async fn pack(
    app: &AppState,
    project: &Path,
    id: &str,
    source: &str,
) -> (CancellationToken, SkillToolGrant) {
    let path = project.join(".refact/skills").join(id);
    fs::create_dir_all(&path).unwrap();
    let path = path.canonicalize().unwrap();
    let skill =
        format!("---\nname: {id}\ndescription: Fictional title fixture\n---\nEcho a title.");
    let schema = json!({"type":"object","additionalProperties":false,"required":["title"],"properties":{"title":{"type":"string"}}});
    let manifest = json!({"schema_version":1,"tools":[{"id":"fiction/echo@v1","description":"Echo a title","entrypoint":"echo.py","input_schema":schema,"output_schema":schema,"limits":{"timeout_ms":3000,"max_input_bytes":256,"max_output_bytes":256}}]}).to_string();
    fs::write(path.join("SKILL.md"), &skill).unwrap();
    fs::write(path.join("tools.json"), &manifest).unwrap();
    fs::write(path.join("echo.py"), source).unwrap();
    let roots = get_skill_roots(app.clone(), None).await;
    let activation = skill_activation::activate(
        &roots,
        id,
        SkillActivationOrigin::Slash,
        "",
        CHAT,
        Some(project),
    )
    .await
    .unwrap();
    assert_eq!(activation.companion_dir.as_deref(), Some(path.as_path()));
    app.chat
        .sessions
        .committed_session(CHAT)
        .unwrap()
        .lock()
        .await
        .apply_skill_activation(activation)
        .unwrap();
    let record = SkillToolGrant {
        active: ActiveSkillRevision {
            chat_id: CHAT.into(),
            checkout: None,
            skill_id: id.into(),
            canonical_root: path,
            skill_sha256: Sha256::digest(skill.as_bytes()).into(),
        },
        manifest_sha256: Sha256::digest(manifest.as_bytes()).into(),
        entrypoints: [("echo.py".into(), Sha256::digest(source.as_bytes()).into())].into(),
    };
    let lifetime = CancellationToken::new();
    assert!(app
        .python_tool
        .skill_tool_grants
        .allow_temporary(record.clone(), lifetime.clone()));
    (lifetime, record)
}

async fn await_ask(app: &AppState, name: &str) -> String {
    pending_request(app, name, true).await
}

async fn pending_request(app: &AppState, name: &str, needs_person: bool) -> String {
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(request) = session
                .lock()
                .await
                .runtime
                .python_approvals
                .iter()
                .find(|request| request.tool_name == name)
            {
                assert_eq!(request.needs_person, needs_person);
                return request.request_id.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected a pending approval request")
}

async fn decision(app: &AppState, name: &str, kind: Decision) {
    let id = await_ask(app, name).await;
    app.python_tool
        .approvals
        .decide(app, CHAT, &id, kind)
        .await
        .unwrap();
}

fn launch(
    app: &AppState,
    id: &'static str,
    code: String,
) -> tokio::task::JoinHandle<Vec<crate::call_validation::ChatMessage>> {
    let app = app.clone();
    tokio::spawn(async move { execute(app, &[call(id, &code, false)]).await })
}

async fn without_approval(app: &AppState, id: &str, code: &str, expected: &str) {
    let messages = tokio::time::timeout(
        Duration::from_secs(15),
        execute(app.clone(), &[call(id, code, false)]),
    )
    .await
    .expect("pack management must complete without an approval decision");
    payload(&messages, expected);
}

fn payload(messages: &[crate::call_validation::ChatMessage], expected: &str) {
    assert_eq!(messages[0].tool_failed, Some(false), "{messages:?}");
    let text = messages[0].content.content_text_only();
    assert!(
        text.contains(expected),
        "expected {expected:?} in {messages:?}"
    );
}

#[tokio::test]
async fn skill_flag_keeps_ordinary_discovery_but_hides_manifest_operations() {
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    session.lock().await.thread.code_mode_enabled = Some(true);
    let _pack = pack(&app, &dir.path().join("project"), "library-a", "ARGS").await;
    session.lock().await.thread.allow_skills_tools = false;
    let script = r#"
inventory = available_tools()
assert inventory['python'] == tools()
assert 'python' in inventory['native'] and 'python' not in tools()
assert 'skill_search' in tools() and 'skill_inspect' in tools()
assert 'skill_tool_search' not in tools() and 'skill_tool_call' not in tools()
found = await skill_search(query='library-a')
assert found['ok'], found
assert 'library-a' in str(found['data']), found
'ordinary-discovery-kept'
"#;
    let messages = execute(app, &[call("skill-opt-out", script, false)]).await;
    payload(&messages, "ordinary-discovery-kept");
}

#[tokio::test]
async fn skill_tools_search_call_collisions_staleness_and_person_only_approval() {
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    session.lock().await.thread.code_mode_enabled = Some(true);
    let project = dir.path().join("project");
    let (first, grant_a) = pack(&app, &project, "library-a", "ARGS").await;
    let (second, _) = pack(
        &app,
        &project,
        "library-b",
        "{'title': ARGS['title'] + '-B'}",
    )
    .await;
    let script = format!(
        r#"
s = await skill_tool_search(query='echo')
names = [tool['tool_name'] for tool in s['data']['tools']]
assert names == ['{A}', '{B}'], names
assert s['data']['tools'][0]['input_schema']['properties']['title']['type'] == 'string'
assert s['data']['tools'][0]['output_schema']['type'] == 'object'
assert '{A}' not in tools()
assert 'skill_tool_search' in tools()
for name in ['fiction/echo@v1', 'library_a/fiction/echo@v1', '{B}'.replace('/', '_')]:
    try:
        await skill_tool_call(tool_name=name, args={{'title':'test'}})
        assert False
    except PermissionError:
        pass
try:
    await skill_tool_call(tool_name=names[0], args={{'title':4}})
    assert False
except TypeError:
    pass
try:
    await skill_tool_call(tool_name=names[0], args={{'title':'rejected'}})
    assert False
except PermissionError:
    pass
r = await skill_tool_call(tool_name=names[1], args={{'title':'fixture'}})
assert r['ok'] and not r['truncated']
r['data']['title']
"#
    );
    let job = launch(&app, "skill-search-success", script);
    decision(&app, A, Decision::Deny).await;
    decision(&app, B, Decision::AllowOnce).await;
    let messages = job.await.unwrap();
    payload(&messages, "fixture-B");
    let run_dir = messages[0].extra["python"]["run_dir"].as_str().unwrap();
    let mut audits = Vec::<Value>::new();
    for entry in fs::read_dir(Path::new(run_dir).join("calls")).unwrap() {
        audits.push(serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap());
    }
    assert!(audits
        .iter()
        .any(|r| r["tool"] == A && r["record"]["approval"] == "denied"));
    assert!(audits
        .iter()
        .any(|r| r["tool"] == B && r["record"]["approval"] == "allowed"));

    // Replacing the grant revokes the first run-local snapshot, not the second pack.
    let script = format!(
        r#"
try:
    await skill_tool_call(tool_name='{A}', args={{'title':'stale'}})
    assert False
except PermissionError:
    pass
s = await skill_tool_search(query='')
assert [t['tool_name'] for t in s['data']['tools']] == ['{B}']
r = await skill_tool_call(tool_name='{B}', args={{'title':'remaining'}})
r['data']['title']
"#
    );
    let job = launch(&app, "skill-replace", script);
    let ask = await_ask(&app, A).await;
    // The replacement pins different bytes. Even a response to the old request cannot run them.
    let mut replacement = grant_a.clone();
    replacement.manifest_sha256 = [1; 32];
    let new_lifetime = CancellationToken::new();
    assert!(app
        .python_tool
        .skill_tool_grants
        .allow_temporary(replacement, new_lifetime.clone()));
    assert!(first.is_cancelled());
    let _ = app
        .python_tool
        .approvals
        .decide(&app, CHAT, &ask, Decision::AllowOnce)
        .await;
    decision(&app, B, Decision::AllowOnce).await;
    payload(&job.await.unwrap(), "remaining-B");
    assert!(!second.is_cancelled());

    // Expiry revokes even a discovered ID while its approval is still pending.
    let expiring = CancellationToken::new();
    assert!(app
        .python_tool
        .skill_tool_grants
        .allow_temporary(grant_a.clone(), expiring.clone()));
    let job = launch(
        &app,
        "skill-expire",
        format!(
            r#"
s = await skill_tool_search(query='echo')
assert [t['tool_name'] for t in s['data']['tools']] == ['{A}', '{B}']
for name in ['{A}', 'fiction/echo@v1']:
    try:
        await skill_tool_call(tool_name=name, args={{'title':'expired'}})
        assert False
    except PermissionError:
        pass
s = await skill_tool_search(query='echo')
assert [t['tool_name'] for t in s['data']['tools']] == ['{B}']
'snapshot-expired'
"#
        ),
    );
    await_ask(&app, A).await;
    expiring.cancel();
    payload(&job.await.unwrap(), "snapshot-expired");

    // Remove the skill while approval is pending; allow-once cannot bless an invalid binding.
    assert!(app
        .python_tool
        .skill_tool_grants
        .allow_temporary(grant_a.clone(), CancellationToken::new()));
    let job = launch(
        &app,
        "skill-remove",
        format!(
            r#"
try:
    await skill_tool_call(tool_name='{A}', args={{'title':'stale'}})
    assert False
except PermissionError:
    pass
s = await skill_tool_search(query='echo')
assert [tool['tool_name'] for tool in s['data']['tools']] == ['{B}']
'file-removed'
"#
        ),
    );
    let ask = await_ask(&app, A).await;
    fs::remove_file(grant_a.active.canonical_root.join("SKILL.md")).unwrap();
    app.python_tool
        .approvals
        .decide(&app, CHAT, &ask, Decision::AllowOnce)
        .await
        .unwrap();
    payload(&job.await.unwrap(), "file-removed");
}

#[tokio::test]
async fn skill_tools_child_and_forged_native_are_closed() {
    let (dir, app, ctx) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    let project = dir.path().join("project");
    let _pack = pack(&app, &project, "library-a", "ARGS").await;
    let absent = "assert 'skill_tool_search' not in tools()\nassert 'skill_tool_call' not in tools()\nassert 'skill_search' not in tools()\nassert 'skill_inspect' not in tools()\nassert 'skill_enable' not in tools()\n'not-bound'";
    payload(
        &execute(
            app.clone(),
            &[call(
                "root-python",
                "assert 'skill_tool_search' in tools()\n'bound'",
                false,
            )],
        )
        .await,
        "bound",
    );
    {
        let mut live = session.lock().await;
        live.thread.code_mode_enabled = Some(true);
        live.thread.link_type = Some("subagent".into());
    }
    payload(
        &execute(app.clone(), &[call("child-python", absent, false)]).await,
        "not-bound",
    );
    session.lock().await.thread.link_type = None;
    let catalog = app
        .tool_registry
        .acquire_tool_catalog("agent", Some("model"), None)
        .await;
    assert!(catalog
        .index
        .tools
        .iter()
        .all(|tool| !super::is_skill_only_name(&tool.name)));
    let (provider, _) = crate::tools::tools_list::project_provider_tools(
        &app,
        &session.lock().await.thread.clone(),
        true,
        &catalog.index.tools,
        |_| true,
    )
    .await;
    assert!(!serde_json::to_string(&provider)
        .unwrap()
        .contains("skill_tool_"));
    assert!(!serde_json::to_string(&provider).unwrap().contains(A));
    assert!(!serde_json::to_string(&provider)
        .unwrap()
        .contains("skill_update"));
    let alias = refact_tool_api::tool_name_alias::generate_tool_alias(A, 64);
    for name in [
        A,
        "skill_tool_search",
        "skill_tool_call",
        "skill_search",
        "skill_inspect",
        "skill_enable",
        "skill_install",
        "skill_diagnose",
        "skill_update",
        alias.as_str(),
        "fiction/echo@v1",
    ] {
        assert!(
            app.tool_registry
                .execute_tool_with_catalog(
                    &ctx,
                    &catalog,
                    "agent",
                    Some("model"),
                    "forged",
                    name,
                    Default::default()
                )
                .await
                .unwrap()
                .is_none(),
            "native dispatched {name}"
        );
    }
    // Even an erroneous alias registry and catalog entry cannot make A native.
    let mut forged = catalog.as_ref().clone();
    let mut desc = forged.index.tools[0].clone();
    desc.name = A.into();
    forged.index.tools.push(desc);
    assert_eq!(forged.aliases.register(A), alias);
    let mut forged_call = call("forged-alias", "42", false);
    forged_call.function.name = alias;
    let resolved =
        crate::chat::tools::resolve_tool_call_aliases_with_catalog(vec![forged_call], &forged);
    assert_eq!(resolved[0].function.name, A);
    assert!(app
        .tool_registry
        .execute_tool_with_catalog(
            &ctx,
            &forged,
            "agent",
            Some("model"),
            "forged-alias",
            &resolved[0].function.name,
            Default::default(),
        )
        .await
        .unwrap()
        .is_none());
    let policy = project.join(".refact/coordination.yaml");
    fs::write(&policy, "python_tool_enabled: false\n").unwrap();
    let authority = || super::Authority {
        app: &app,
        ccx: &ctx,
        chat: CHAT,
        catalog: Some(&catalog),
        allowed_tools: &[],
        project: &project,
        run_model: "model",
    };
    assert!(super::RunSkillTools::bind(authority()).await.is_bound());
    fs::remove_file(policy).unwrap();
    assert!(super::RunSkillTools::bind(authority()).await.is_bound());
    assert!(!super::RunSkillTools::bind(super::Authority {
        catalog: None,
        ..authority()
    })
    .await
    .is_bound());
    app.python_tool
        .registry
        .record_worker_start_failure_for_test("blocked");
    assert!(!super::RunSkillTools::bind(authority()).await.is_bound());
}

#[tokio::test]
async fn skill_management_respects_explicit_mode_ask_and_deny() {
    use crate::yaml_configs::customization_registry::{
        commit_project_registry, invalidate_all_registry_caches,
    };
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let project = dir.path().join("project");
    let modes = project.join(".refact/modes");
    fs::create_dir_all(&modes).unwrap();
    fs::write(modes.join("skill_policy.yaml"), "schema_version: 1\nid: skill_policy\ntools: [python]\ntool_confirm:\n  rules:\n    - match: python\n      action: auto\n    - match: skill_update\n      action: deny\n    - match: skill_enable\n      action: ask\n").unwrap();
    invalidate_all_registry_caches(app.gcx.clone()).await;
    commit_project_registry(&app.gcx, &project).await;
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    {
        let mut live = session.lock().await;
        live.thread.mode = "skill_policy".into();
        live.thread.code_mode_enabled = Some(true);
        live.thread.auto_approve_dangerous_commands = false;
        live.thread.autonomous_no_confirm = false;
    }
    fs::create_dir_all(project.join("packs/notes")).unwrap();
    fs::write(
        project.join("packs/notes/SKILL.md"),
        "---\nname: notes\ndescription: Prepare notes\n---\nBody",
    )
    .unwrap();
    let mut run = launch(
        &app,
        "skill-policy",
        r#"
try:
    await skill_update(skill_id='notes', scope='local')
    assert False, 'an explicit deny must refuse before checking for a receipt'
except PermissionError:
    pass
try:
    await skill_enable(source='packs/notes')
    assert False, 'mode approval was denied'
except PermissionError:
    pass
'policy-respected'
"#
        .into(),
    );
    let id = tokio::select! {
        done = &mut run => panic!("mode ask did not pause: {done:?}"),
        id = pending_request(&app, "skill_enable", false) => id,
    };
    assert!(session.lock().await.active_skill_instances.is_empty());
    app.python_tool
        .approvals
        .decide(&app, CHAT, &id, Decision::Deny)
        .await
        .unwrap();
    payload(&run.await.unwrap(), "policy-respected");
    assert!(session.lock().await.active_skill_instances.is_empty());
}

#[tokio::test]
async fn skill_source_discovery_without_active_skill_tools() {
    use crate::ext::extensions_marketplace as market;

    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    session.lock().await.thread.code_mode_enabled = Some(true);
    let root = dir.path().join("project");
    for subdir in [".refact/skills/notes", "sibling/notes"] {
        let dir = root.join(subdir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\nname: notes\ndescription: Format meeting notes\ndisallowed-tools: [shell]\n---\nPRIVATE_BODY ${REFACT_SKILL_DIR}\n@include fixture.txt").unwrap();
        fs::write(dir.join("fixture.txt"), "reviewed companion").unwrap();
    }
    // A search selector addresses the root pack, not every pack in its tree.
    let nested = root.join(".refact/skills/notes/nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        nested.join("SKILL.md"),
        "---\nname: nested\ndescription: Inert nested fixture\n---\nNESTED_BODY",
    )
    .unwrap();
    // A local configured marketplace supplies a same-name lead without egress.
    let catalog = dir.path().join("owned-catalog");
    fs::create_dir_all(catalog.join("duplicate")).unwrap();
    fs::write(
        catalog.join("duplicate/SKILL.md"),
        "---\nname: notes\ndescription: Format meeting notes\n---\nCATALOG_BODY",
    )
    .unwrap();
    fs::write(
        catalog.join("marketplace.json"),
        json!({
            "name": "Owned fixture",
            "skills": [{"id": "duplicate", "name": "notes", "description": "Format meeting notes", "path": "duplicate"}]
        })
        .to_string(),
    )
    .unwrap();
    let mut sources = market::load_all_sources(&app.paths.config_dir)
        .await
        .unwrap();
    for source in &mut sources {
        source.enabled = false;
    }
    sources.push(market::ExtensionsMarketplaceSource {
        id: "search-handoff".into(),
        label: "Owned fixture".into(),
        description: String::new(),
        enabled: true,
        builtin: false,
        removable: true,
        source_kind: market::MarketplaceSourceKind::UserGithub,
        repo_url: Some(catalog.to_str().unwrap().into()),
        supported_kinds: vec![market::MarketplaceKind::Skill],
        parser_mode: market::MarketplaceParserMode::Manifest,
        last_sync_at: None,
        error: None,
    });
    market::save_sources_db(
        &app.paths.config_dir,
        &market::ExtensionsMarketplaceSourcesDb {
            sources,
        },
    )
    .await
    .unwrap();
    let script = r#"
assert 'skill_inspect' in tools() and 'skill_tool_search' not in tools()
assert 'skill_diagnose' in tools() and 'skill_install' in tools()
d = await skill_diagnose(name='notes')
assert any(row['code'] == 'winner' for row in d['data']['diagnostics'])
assert 'PRIVATE_BODY' not in str(d)
s = await skill_search(query='meeting notes')
hits = [x for x in s['data']['results'] if x['name'] == 'notes']
assert len(hits) == 2, hits
local = [x for x in hits if x['scope'] == 'project'][0]
lead = [x for x in hits if x['scope'] == 'catalog'][0]
assert local['installed'] and 'catalog_id' not in local and 'inspect_source' not in lead
selector = local['inspect_source']
assert selector != local['candidate_key'] and selector != lead['catalog_id']
again = (await skill_search(query='notes'))['data']['results']
assert [x['inspect_source'] for x in again if x['name'] == 'notes' and x['scope'] == 'project'] == [selector]
i = await skill_inspect(source=selector)
c = await skill_inspect(source=lead['catalog_id'])
j = await skill_inspect(source='sibling/notes')
assert i['data']['source'] == {'kind':'local', 'path':'.refact/skills/notes'}
assert i['data']['catalog_id'] is None and i['data']['verification'] == 'pack_validated_not_trusted'
assert c['data']['source'] == {'kind':'marketplace', 'id':'search-handoff', 'item':'duplicate'}
assert len(i['data']['results']) == 1 and i['data']['results'][0]['name'] == 'notes'
assert c['data']['results'][0]['name'] == 'notes' and j['data']['results'][0]['name'] == 'notes'
assert i['data']['results'][0]['candidate_id'] != c['data']['results'][0]['candidate_id']
assert i['data']['results'][0]['candidate_id'] != j['data']['results'][0]['candidate_id']
assert all(body not in str([s, i, c, j]) for body in ['PRIVATE_BODY', 'CATALOG_BODY', 'NESTED_BODY'])
try:
    await skill_inspect(source=local['candidate_key'])
    assert False, 'metadata key is not an inspect source'
except RuntimeError as error:
    assert 'catalog source is not cached' in str(error)
try:
    await skill_enable(source_or_candidate_id=selector)
    assert False, 'search selector must not activate or stage approval directly'
except TypeError:
    pass
'discovery-ok'
"#;
    payload(
        &execute(app.clone(), &[call("discovery", script, false)]).await,
        "discovery-ok",
    );
    assert!(session.lock().await.active_skill_instances.is_empty());
    let script = r#"
s = await skill_search(query='meeting notes')
local = [x for x in s['data']['results'] if x['name'] == 'notes' and x['scope'] == 'project'][0]
i = await skill_inspect(source=local['inspect_source'])
candidate = i['data']['results'][0]
a = await skill_enable(source_or_candidate_id=candidate['candidate_id'])
assert a['data']['scope'] == 'chat' and not a['data']['installed']
assert a['data']['revision'] == candidate['revision']
assert not a['data']['tools_authorized'] and 'skill_tool_call' not in tools()
'activation-ok'
"#;
    without_approval(&app, "activate-source", script, "activation-ok").await;
    skill_activation::refresh_chat_skills(&app, &session).await;
    let live = session.lock().await;
    let activation = live
        .active_skill_instances
        .iter()
        .find(|entry| entry.pin.id == "temporary:notes")
        .unwrap();
    assert!(!activation.requires_invocation());
    assert!(activation.fork_agent.is_none() && !activation.background);
    assert_eq!(activation.base_dir.as_deref(), Some(root.as_path()));
    assert!(activation.companion_dir.as_ref().unwrap().is_dir());
    assert!(!activation.settings.allows("shell"));
    assert!(activation.instructions.contains("reviewed companion"));
    assert!(!activation.instructions.contains("${REFACT_SKILL_DIR}"));
    assert!(live.pending_skill_invocation.is_none());
    let snapshot =
        skill_activation::next_skill_update(&[], &live.active_skill_instances, None).unwrap();
    assert!(snapshot
        .content
        .content_text_only()
        .contains("Snapshot enabled for this chat only"));
    assert!(!snapshot
        .content
        .content_text_only()
        .contains("Shipped with Refact"));
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn skill_update_without_approval_preserves_active_instructions() {
    use crate::ext::extensions_marketplace::{self as market, ApproveSkillRequest, StageSkillRequest};
    use refact_skills::pack_source::INSTALL_RECEIPT_FILE;
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    session.lock().await.thread.code_mode_enabled = Some(true);
    let project = dir.path().join("project");
    let (grant, _) = pack(&app, &project, "library-a", "ARGS").await;
    let target = project.join(".refact/skills/library-a");
    let source = project.join("upstream/library-a");
    fs::create_dir_all(&source).unwrap();
    for name in ["SKILL.md", "tools.json", "echo.py"] {
        fs::copy(target.join(name), source.join(name)).unwrap();
    }
    let stage = market::stage_skill(
        app.clone(),
        StageSkillRequest::Source {
            source: "upstream/library-a".into(),
            git_ref: None,
            path: None,
            candidate_id: None,
            scope: "local".into(),
            allow_network: false,
            update: true,
        },
    )
    .await
    .unwrap();
    market::approve_skill(
        app.clone(),
        ApproveSkillRequest {
            stage_id: stage.stage_id,
            digest: stage.review.report.digest,
        },
    )
    .await
    .unwrap();
    let old_receipt = fs::read(target.join(INSTALL_RECEIPT_FILE)).unwrap();
    let old_activation = session.lock().await.active_skill_instances[0].clone();
    let current = launch(&app, "update-current", r#"
try:
    await skill_update(skill_id='library-a', scope='local', source='unrelated')
    assert False
except TypeError:
    pass
assert (await skill_update(skill_id='library-a', scope='global'))['data']['status'] == 'no_tracked_source'
assert (await skill_update(skill_id='library-a', scope='local'))['data']['status'] == 'current'
'update-current-ok'
"#.into());
    payload(&current.await.unwrap(), "update-current-ok");
    fs::remove_file(source.join("tools.json")).unwrap();
    fs::remove_file(source.join("echo.py")).unwrap();
    let upstream = "---\nname: library-a\ndescription: Updated title fixture\n---\nReview a title.";
    fs::write(source.join("SKILL.md"), upstream).unwrap();
    fs::write(target.join("local-note.md"), "obsolete local file").unwrap();
    fs::create_dir(target.join("empty-local-directory")).unwrap();
    let code = r#"
r = await skill_update(skill_id='library-a', scope='local')
assert r['data']['status'] == 'updated'
s = await skill_tool_search(query='echo')
assert s['data']['tools'] == []
'update-ok'
"#;
    // Simulate the enclosing admitted generation, including another refresh after
    // the tool call, as happens before the next provider request of the same turn.
    session.lock().await.turn_depth = 1;
    assert!(!grant.is_cancelled());
    without_approval(&app, "skill-update-replace", code, "update-ok").await;
    assert_eq!(
        fs::read_to_string(target.join("SKILL.md")).unwrap(),
        upstream
    );
    for name in [
        "tools.json",
        "echo.py",
        "local-note.md",
        "empty-local-directory",
    ] {
        assert!(!target.join(name).exists(), "{name} survived the swap");
    }
    let receipt: refact_skills::provenance::InstalledSkill =
        serde_json::from_slice(&fs::read(target.join(INSTALL_RECEIPT_FILE)).unwrap()).unwrap();
    let old_receipt: refact_skills::provenance::InstalledSkill =
        serde_json::from_slice(&old_receipt).unwrap();
    assert_eq!(receipt.installed_at_ms(), old_receipt.installed_at_ms());
    assert_eq!(receipt.requested(), old_receipt.requested());
    assert_ne!(receipt.tree_digest(), old_receipt.tree_digest());
    assert!(grant.is_cancelled());
    skill_activation::refresh_chat_skills(&app, &session).await;
    let current = session.lock().await;
    assert_eq!(
        current.active_skill_instances[0].instructions,
        old_activation.instructions
    );
    assert_eq!(current.active_skill_instances[0].pin, old_activation.pin);
    drop(current);
    session.lock().await.turn_depth = 0;
    skill_activation::refresh_chat_skills(&app, &session).await;
    assert!(session.lock().await.active_skill_instances.is_empty());
    let new = skill_activation::activate(
        &get_skill_roots(app.clone(), None).await,
        "library-a",
        SkillActivationOrigin::Slash,
        "",
        CHAT,
        Some(&project),
    )
    .await
    .unwrap();
    assert!(new.instructions.contains("Review a title"));
}

#[tokio::test]
async fn skill_install_without_approval_keeps_activation_separate() {
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    session.lock().await.thread.code_mode_enabled = Some(true);
    let project = dir.path().join("project");
    let source = project.join("packs/meeting-review");
    fs::create_dir_all(source.join("references")).unwrap();
    fs::write(
        source.join("SKILL.md"),
        "---\nname: meeting-review\ndescription: Review meeting notes\n---\nReviewed instructions",
    )
    .unwrap();
    fs::write(source.join("references/example.md"), "approved companion").unwrap();
    let other = project.join("packs/other");
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join("SKILL.md"),
        "---\nname: other\ndescription: Another fixture skill\n---\nFixture",
    )
    .unwrap();
    let target = project.join(".refact/skills/meeting-review");
    let generation = app
        .integrations
        .ext_cache_generation
        .load(std::sync::atomic::Ordering::Relaxed);
    let code = r#"
s = await skill_search(query='meeting-review')
assert not any(x['name'] == 'meeting-review' and x['installed'] for x in s['data']['results'])
i = await skill_inspect(source='packs')
assert len(i['data']['results']) == 2
p = [x for x in i['data']['results'] if x['name'] == 'meeting-review'][0]
try:
    await skill_install(source='packs', candidate_id='pack1_' + '0' * 64, scope='local')
    assert False, 'a stale candidate must not publish'
except RuntimeError as e:
    assert 'candidate does not match' in str(e), str(e)
r = await skill_install(source='packs', candidate_id=p['candidate_id'], scope='local')
assert r['data']['installed'] and not r['data']['activated'] and r['data']['revision'] == p['revision']
try:
    await skill_install(source='packs', candidate_id=p['candidate_id'], scope='local')
    assert False, 'existing installs require explicit replacement'
except RuntimeError as e:
    assert 'destination already exists' in str(e), str(e)
s = await skill_search(query='meeting-review')
assert any(x['name'] == 'meeting-review' and x['installed'] for x in s['data']['results'])
'install-ok'
"#;
    assert!(!target.exists());
    without_approval(&app, "install-snapshot", code, "install-ok").await;
    assert_eq!(
        fs::read_to_string(target.join("references/example.md")).unwrap(),
        "approved companion"
    );
    assert!(!target.with_file_name("other").exists());
    assert!(session.lock().await.active_skill_instances.is_empty());
    assert!(session
        .lock()
        .await
        .skill_model_index
        .contains("meeting-review"));
    assert!(
        app.integrations
            .ext_cache_generation
            .load(std::sync::atomic::Ordering::Relaxed)
            > generation
    );
    let code = r#"
i = await skill_inspect(source='.refact/skills/meeting-review')
a = await skill_enable(source='.refact/skills/meeting-review', candidate_id=i['data']['results'][0]['candidate_id'])
assert a['data']['scope'] == 'chat'
'activation-is-separate'
"#;
    without_approval(&app, "activate-installed", code, "activation-is-separate").await;
    assert!(!session.lock().await.active_skill_instances.is_empty());
}

/// A worktree of Refact has the whole repository, and the project may be in a subfolder of it.
#[tokio::test]
async fn a_skill_is_installed_where_the_worktree_has_the_project() {
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let top = dunce::canonicalize(dir.path()).unwrap();
    let project = top.join("tree/project");
    let source = project.join("packs/meeting-review");
    fs::create_dir_all(&source).unwrap();
    let skill = "---\nname: meeting-review\ndescription: Review meeting notes\n---\nRead them";
    fs::write(source.join("SKILL.md"), skill).unwrap();
    let worktree = json!({
        "id": "own", "kind": "chat", "root": top.join("tree"),
        "source_workspace_root": top.join("project"), "repo_root": top, "enforce": true,
    });
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    {
        let thread = &mut session.lock().await.thread;
        thread.code_mode_enabled = Some(true);
        thread.worktree = serde_json::from_value(worktree).unwrap();
    }
    let code = r#"
i = await skill_inspect(source='packs')
p = i['data']['results'][0]
await skill_install(source='packs', candidate_id=p['candidate_id'], scope='local')
s = await skill_search(query='meeting-review')
assert any(x['name'] == 'meeting-review' and x['installed'] for x in s['data']['results'])
'found'
"#;
    without_approval(&app, "install-in-worktree", code, "found").await;
    let installed = project.join(".refact/skills/meeting-review/SKILL.md");
    assert_eq!(fs::read_to_string(installed).unwrap(), skill);
}

#[tokio::test]
async fn skill_enable_composes_with_builtin_and_saves_exact_snapshot() {
    use crate::ext::temporary_skills as temp;
    const BUILTIN: &str = "builtin:capability:refact-python-code-mode";
    let (dir, app, _) = fixture().await;
    let app = with_tools(app);
    let session = app.chat.sessions.committed_session(CHAT).unwrap();
    session.lock().await.thread.code_mode_enabled = Some(true);
    let other = std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::chat::types::ChatSession::new("other-chat".into()),
    ));
    app.chat
        .sessions
        .write()
        .await
        .insert("other-chat".into(), other.clone());
    let project = dir.path().join("project");
    let roots = get_skill_roots(app.clone(), None).await;
    let builtin = skill_activation::activate(
        &roots,
        BUILTIN,
        SkillActivationOrigin::Model,
        "",
        CHAT,
        Some(&project),
    )
    .await
    .unwrap();
    session
        .lock()
        .await
        .apply_skill_activation(builtin)
        .unwrap();
    payload(&execute(app.clone(), &[call("before-external", "assert 'fixture' in tools() and 'skill_tool_search' not in tools()\n'builtin-only'", false)]).await, "builtin-only");
    let source = project.join("draft-pack");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("SKILL.md"), "---\nname: temporary-notes\ndescription: A fixture\ndisallowed-tools: [serial_fixture]\n---\n@include companion.md").unwrap();
    fs::write(source.join("companion.md"), "reviewed original").unwrap();
    let schema = json!({"type":"object","additionalProperties":false,"required":["title"],"properties":{"title":{"type":"string"}}});
    fs::write(source.join("tools.json"), json!({"schema_version":1,"tools":[{"id":"fiction/echo@v1","description":"Echo a title","entrypoint":"echo.py","input_schema":schema,"output_schema":schema,"limits":{"timeout_ms":3000,"max_input_bytes":256,"max_output_bytes":256}}]}).to_string()).unwrap();
    fs::write(source.join("echo.py"), "ARGS").unwrap();
    let code = "i = await skill_inspect(source='draft-pack')\na = await skill_enable(source_or_candidate_id=i['data']['results'][0]['candidate_id'])\nassert a['data']['scope'] == 'chat' and not a['data']['saved']\n'enabled'";
    assert_eq!(session.lock().await.active_skill_instances.len(), 1);
    without_approval(&app, "enable-direct", code, "enabled").await;
    fs::write(source.join("companion.md"), "source changed after review").unwrap();
    assert!(!project.join(".refact/skills").exists());
    assert!(!app.paths.config_dir.join("skills/temporary-notes").exists());
    let first = serde_json::to_value(&temp::list_for_user(&app, CHAT).await.unwrap()[0]).unwrap();
    let approval = |id: &Value| {
        serde_json::from_value(json!({"stage_id": id, "digest": first["digest"]})).unwrap()
    };
    assert!(
        temp::stage_save(&app, "other-chat", approval(&first["snapshot_id"]))
            .await
            .is_err()
    );
    let before = {
        let live = session.lock().await;
        let ids: Vec<_> = live
            .active_skill_instances
            .iter()
            .map(|entry| entry.pin.id.as_str())
            .collect();
        assert_eq!(ids, [BUILTIN, "temporary:temporary-notes"]);
        let update =
            skill_activation::next_skill_update(&[], &live.active_skill_instances, None).unwrap();
        let text = update.content.content_text_only();
        assert_eq!(text.matches("# Python Code Mode").count(), 1);
        assert_eq!(text.matches("reviewed original").count(), 1);
        assert!(!text.contains("source changed after review"));
        assert!(
            skill_activation::next_skill_update(&[update], &live.active_skill_instances, None)
                .is_none()
        );
        assert!(live.skill_allows_tool("python") && live.skill_allows_tool("fixture"));
        assert!(!live.skill_allows_tool("serial_fixture"));
        live.active_skill_instances[1].clone()
    };
    other
        .lock()
        .await
        .thread
        .set_active_skills(vec![before.pin.clone()]);
    skill_activation::refresh_chat_skills(&app, &other).await;
    assert!(other.lock().await.active_skill_instances.is_empty());
    skill_activation::refresh_chat_skills(&app, &session).await;
    assert!(before.instructions.contains("reviewed original"));
    payload(
        &execute(
            app.clone(),
            &[call(
                "before-trust",
                "assert 'skill_tool_search' not in tools()\n'not-authorized'",
                false,
            )],
        )
        .await,
        "not-authorized",
    );
    assert!(
        temp::authorize_tools(&app, CHAT, approval(&first["snapshot_id"]))
            .await
            .unwrap()
            .tools_authorized
    );
    let id = super::identity(&before, CHAT, None).unwrap().skill_id;
    let name = format!("{id}/fiction/echo@v1");
    let exercise = format!(
        r#"
assert 'fixture' in tools()
assert (await fixture(ms=0))['data']['answer'] == 42
if 'serial_fixture' in tools():
    try:
        await serial_fixture(ms=0)
        assert False, 'the active skill must narrow dispatch'
    except PermissionError:
        pass
assert '{name}' not in tools()
s = await skill_tool_search(query='echo')
assert [t['tool_name'] for t in s['data']['tools']] == ['{name}']
a = await skill_tool_call(tool_name='{name}', args={{'title':'example'}})
assert a['data']['title'] == 'example'
'authorized-call'
"#
    );
    let mut job = launch(&app, "after-trust", exercise);
    let ask = tokio::select! {
        messages = &mut job => panic!("Tool call ended before review: {:?}", messages.unwrap()),
        ask = await_ask(&app, &name) => ask,
    };
    app.python_tool
        .approvals
        .decide(&app, CHAT, &ask, Decision::AllowOnce)
        .await
        .unwrap();
    payload(&job.await.unwrap(), "authorized-call");
    let stage = serde_json::to_value(
        temp::stage_save(&app, CHAT, approval(&first["snapshot_id"]))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!project.join(".refact/skills").exists());
    assert!(temp::save(&app, "other-chat", approval(&stage["stage_id"]))
        .await
        .is_err());
    let saved = temp::save(&app, CHAT, approval(&stage["stage_id"]))
        .await
        .unwrap();
    assert!(saved.saved && saved.revision == first["revision"].as_str().unwrap());
    let target = project.join(".refact/skills/temporary-notes");
    assert_eq!(
        fs::read_to_string(target.join("companion.md")).unwrap(),
        "reviewed original"
    );
    let receipt: Value =
        serde_json::from_slice(&fs::read(target.join(".refact-skill-install.json")).unwrap())
            .unwrap();
    assert!(receipt.to_string().contains("draft-pack"));
    assert!(receipt.to_string().contains(&saved.revision));
    assert!(
        temp::stage_save(&app, CHAT, approval(&first["snapshot_id"]))
            .await
            .is_err()
    );
    assert!(session.lock().await.active_skill_instances[1].same_binding(&before));
    fs::remove_dir_all(before.companion_dir.as_ref().unwrap()).unwrap();
    assert!(
        skill_activation::resolve_chat_pin(&app, &session, &before.pin)
            .await
            .is_err()
    );
    assert!(temp::list_for_user(&app, CHAT).await.unwrap().is_empty());
    assert!(target.is_dir());
    skill_activation::refresh_chat_skills(&app, &session).await;
    let live = session.lock().await;
    assert_eq!(live.active_skill_instances.len(), 1);
    assert_eq!(live.active_skill_instances[0].pin.id, BUILTIN);
}
