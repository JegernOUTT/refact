//! Provider-wire assertions via a real daemon worker, with no external traffic.
use super::*;
use axum::{
    extract::Query,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use refact_runtime_api::event_bus::DataType;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    net::TcpListener,
    path::Path,
};
use tokio::sync::mpsc;

const QUERY: &str = "owned synthetic skill lead";
const LEAD: &str = "https://localhost/owned-fixture/SKILL.md";
const MANIFEST: &str =
    "---\nname: worker-echo\ndescription: Owned echo fixture\n---\nEcho instructions V1\n";
const RECEIPT: &str = ".refact-skill-install.json";

fn write(path: &Path, content: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn file_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| !entry.file_type().is_dir())
        .map(|entry| {
            assert!(entry.file_type().is_file(), "{:?}", entry.path());
            let relative = entry.path().strip_prefix(root).unwrap();
            (
                relative.to_str().unwrap().to_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

async fn value(response: reqwest::Response) -> Value {
    let status = response.status();
    let path = response.url().path().to_owned();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "HTTP {status} at {path}: {text}");
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path}: {error}: {text}"))
}

fn approval(staged: &Value) -> Value {
    assert!(staged["stage_id"].is_string(), "{staged}");
    assert!(staged["review"]["digest"].is_string(), "{staged}");
    json!({"stage_id": staged["stage_id"], "digest": staged["review"]["digest"]})
}

fn tool_response(id: &str, name: &str, args: Value) -> Value {
    json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}
    }]},"finish_reason":"tool_calls"}]})
}

fn tool_result<'a>(request: &'a Value, id: &str) -> &'a Value {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
        .unwrap_or_else(|| panic!("missing tool result {id}: {request}"))
}

fn assert_python_result(request: &Value, id: &str, expected: &str) {
    let content = &tool_result(request, id)["content"];
    let text = content.as_str().expect("textual Python result");
    assert!(!text.starts_with("Error:"), "{text}");
    let result = text.split_once("Result:\n").map(|(_, result)| result);
    assert!(
        result.is_some_and(|result| result.split("\n\n").next().unwrap().contains(expected)),
        "{text}"
    );
}

async fn take<T>(receiver: &mut mpsc::UnboundedReceiver<T>, failure: &str) -> T {
    tokio::time::timeout(Duration::from_secs(20), receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("{failure}"))
        .unwrap()
}

async fn decide(
    daemon: &DaemonProcess,
    commands: &str,
    bus: &mut TestBus,
    tool: &str,
    decision: &str,
    preview: &str,
) {
    let ask = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let record = bus.next_data().await.unwrap();
            if record.data_type == DataType::Delta
                && record.payload["type"] == "python_approval_requested"
            {
                assert_eq!(
                    record.payload["request"]["tool_name"], tool,
                    "{}",
                    record.payload
                );
                break record.payload["request"].clone();
            }
            assert_ne!(record.data_type, DataType::Gap, "{record:?}");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing approval for {tool}"));
    assert_eq!(ask["needs_person"], true, "{ask}");
    assert!(ask.to_string().contains(preview), "{ask}");
    assert_eq!(
        value(
            daemon
                .post_json(
                    commands,
                    json!({
                        "type":"python_approval_decision", "client_request_id":uuid::Uuid::new_v4(),
                        "request_id":ask["request_id"], "decision":decision
                    })
                )
                .await
        )
        .await["status"],
        "ok"
    );
}

async fn send(daemon: &DaemonProcess, commands: &str, id: &str) {
    let response = daemon
        .post_json(
            commands,
            json!({
                "type":"user_message", "client_request_id":id,
                "content":"Run the owned Skills fixture.", "suppress_auto_enrichment":true
            }),
        )
        .await;
    value(response).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned daemon E2E runner and atomic directory exchange"]
async fn daemon_skill_search_and_code_mode_tool_lifecycle() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("worker-skill-code-mode");
    let root = project.path();
    let config = dirs.home_dir.join(".config");
    // Keep the installed copy discoverable without automatically activating it
    // in the new chat; the isolation probe is about the old temporary snapshot.
    write(&root.join(".refact/skills.yaml"), "auto_trigger: off\n");
    let echo = root.join("packs/worker-echo");
    write(&echo.join("SKILL.md"), MANIFEST);
    write(&echo.join("references/obsolete.md"), "owned companion");
    let schema = json!({"type":"object", "additionalProperties":false,
        "required":["label"], "properties":{"label":{"type":"string"}}});
    write(
        &echo.join("tools.json"),
        json!({"schema_version":1,"tools":[{
            "id":"fixture/echo@v1", "description":"Echo a fixture label", "entrypoint":"echo.py",
            "input_schema":schema, "output_schema":schema,
            "limits":{"timeout_ms":3000,"max_input_bytes":256,"max_output_bytes":256}
        }]})
        .to_string(),
    );
    write(&echo.join("echo.py"), "ARGS\n");
    let install_manifest = "---\nname: worker-install\ndescription: Owned install fixture\n---\nInstall instructions V1\n";
    write(
        &root.join("packs/worker-install/SKILL.md"),
        install_manifest,
    );

    // The ordinary search adapter has a documented configurable SearXNG endpoint.
    // Its lead is deliberately not fetchable by the distinct public-HTTPS pack resolver.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let (search_tx, mut search_rx) = mpsc::unbounded_channel();
    let (provider_tx, mut provider_rx) = mpsc::unbounded_channel();
    let (reply_tx, reply_rx) = mpsc::unbounded_channel::<Value>();
    let replies = std::sync::Arc::new(tokio::sync::Mutex::new(reply_rx));
    let server = Router::new()
        .route(
            "/search",
            get(move |Query(parameters): Query<HashMap<String, String>>| {
                let search_tx = search_tx.clone();
                async move {
                    search_tx.send(parameters).unwrap();
                    Json(
                        json!({"results":[{"title":"Owned skill fixture", "url":LEAD,
                    "content":"Unverified discovery lead; not pack bytes."}]}),
                    )
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |Json(request): Json<Value>| {
                let provider_tx = provider_tx.clone();
                let replies = replies.clone();
                async move {
                    provider_tx.send(request).unwrap();
                    let chunk = replies.lock().await.recv().await.unwrap();
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                    )
                        .into_response()
                }
            }),
        );
    let server = tokio::spawn(
        axum::Server::from_tcp(listener)
            .unwrap()
            .serve(server.into_make_service()),
    );
    let providers = refact_at_web::web_search::provider_catalog()
        .iter()
        .map(|info| (info.id.to_string(), json!({"enabled":info.id == "searxng"})))
        .collect::<serde_json::Map<_, _>>();
    write(
        &config.join("refact/web-search.yaml"),
        json!({
            "searxng_url":format!("http://{address}"), "providers":providers
        })
        .to_string(),
    );
    write(
        &config.join("refact/providers.d/localstub.yaml"),
        format!(
            concat!(
        "base_provider: custom\ndisplay_name: Local stub\nenabled: true\napi_key: local-only\n",
        "chat_endpoint: http://{}/v1/chat/completions\nwire_format: openai_chat_completions\n",
        "enabled_models: [fixture]\ncustom_models:\n  fixture:\n    n_ctx: 32768\n",
        "    supports_tools: true\n    max_output_tokens: 2048\n"
    ),
            address
        ),
    );
    let env = [
        ("REFACT_DISABLE_SCHEDULER", "1"),
        ("REFACT_DAEMON_NO_UPGRADE", "1"),
        ("XDG_CONFIG_HOME", config.to_str().unwrap()),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
    ];
    let daemon = DaemonProcess::start_with_extra_env(&dirs, &env).await;
    let opened = open_project(&daemon, root).await;
    let project_id = opened["project_id"].as_str().unwrap();
    assert_project_worker_ready(&daemon, project_id).await;
    let api = format!("/p/{project_id}/v1");
    let chat = value(daemon.post_json(&format!("{api}/chats"), json!({
        "client_request_id":"owned-skills", "seed":{"model":"localstub/fixture","code_mode_enabled":true}
    })).await).await;
    let id = chat["chat_id"].as_str().unwrap();
    let commands = format!("{api}/chats/{id}/commands");
    let temp = format!("{api}/skills/temporary/{id}");
    let mut bus = daemon.project_bus(project_id).await;
    bus.replace(&[(
        Topic::ChatThread,
        Scope::Project {
            project_id: project_id.into(),
            chat_id: Some(id.into()),
            resource_id: None,
            variant: None,
        },
    )])
    .await
    .unwrap();
    snapshot_where(&mut bus, Topic::ChatThread, Duration::from_secs(20), |v| {
        v["type"] == "snapshot"
    })
    .await;

    // Code Mode calls the ordinary web tool, not skill_search or a marketplace.
    send(&daemon, &commands, "ordinary-search").await;
    let request = take(&mut provider_rx, "first provider request").await;
    let tools = request["tools"].as_array().unwrap();
    assert!(
        tools.iter().any(|t| t["function"]["name"] == "python"),
        "{tools:?}"
    );
    let search_code = format!(
        "r = await web_search(query='{QUERY}')\nassert '{LEAD}' in r['text'], r\nr['text']"
    );
    reply_tx
        .send(tool_response(
            "ordinary-search-call",
            "python",
            json!({"code":search_code}),
        ))
        .unwrap();
    let parameters = take(
        &mut search_rx,
        "SearXNG did not receive the ordinary search",
    )
    .await;
    assert_eq!(parameters["q"], QUERY);
    assert_eq!(parameters["format"], "json");
    let request = take(
        &mut provider_rx,
        "ordinary search result did not return to the provider",
    )
    .await;
    assert_python_result(&request, "ordinary-search-call", LEAD);

    let code = format!(
        r#"
try:
    await skill_inspect(source='{LEAD}')
    assert False, 'source access must require consent'
except PermissionError as e:
    assert 'Person-only approval not granted' in str(e), str(e)
try:
    await skill_inspect(source='{LEAD}')
    assert False, 'approving a source must not bypass network policy'
except RuntimeError as e:
    assert 'not allowed by network or workspace policy' in str(e), str(e)
try:
    await skill_search(query='owned registry term', provider='clawhub')
    assert False, 'remote search must require consent'
except PermissionError as e:
    assert 'Person-only approval not granted' in str(e), str(e)
i = await skill_inspect(source='packs/worker-install')
assert i['data']['verification'] == 'pack_validated_not_trusted'
p = i['data']['results'][0]
assert p['name'] == 'worker-install' and not p['installed']
try:
    await skill_install(source='packs/worker-install', candidate_id=p['candidate_id'], scope='local')
    assert False, 'denied install must not publish'
except PermissionError:
    pass
r = await skill_install(source='packs/worker-install', candidate_id=p['candidate_id'], scope='local')
assert r['data']['installed'] and not r['data']['activated'] and r['data']['revision'] == p['revision']
'owned-sources-passed'
"#
    );
    reply_tx
        .send(tool_response("source-call", "python", json!({"code":code})))
        .unwrap();
    decide(&daemon, &commands, &mut bus, "skill_inspect", "deny", LEAD).await;
    decide(
        &daemon,
        &commands,
        &mut bus,
        "skill_inspect",
        "allow_once",
        LEAD,
    )
    .await;
    decide(
        &daemon,
        &commands,
        &mut bus,
        "skill_search",
        "deny",
        "owned registry term",
    )
    .await;
    let installed = root.join(".refact/skills/worker-install");
    decide(
        &daemon,
        &commands,
        &mut bus,
        "skill_install",
        "deny",
        "worker-install",
    )
    .await;
    assert!(!installed.exists());
    decide(
        &daemon,
        &commands,
        &mut bus,
        "skill_install",
        "allow_once",
        "worker-install",
    )
    .await;
    let request = take(
        &mut provider_rx,
        "source results did not return to the provider",
    )
    .await;
    assert_python_result(&request, "source-call", "owned-sources-passed");
    assert_eq!(
        fs::read_to_string(installed.join("SKILL.md")).unwrap(),
        install_manifest
    );
    let install_receipt: Value =
        serde_json::from_slice(&fs::read(installed.join(RECEIPT)).unwrap()).unwrap();
    assert!(
        install_receipt["requested"]["path"] == "packs/worker-install",
        "{install_receipt}"
    );
    assert_eq!(value(daemon.get(&temp).await).await, json!([]));

    // Activate a different workspace pack while the scripted model is waiting.
    let staged = value(
        daemon
            .post_json(
                &format!("{temp}/stage"),
                json!({"source":"packs/worker-echo"}),
            )
            .await,
    )
    .await;
    let enabled = value(
        daemon
            .post_json(&format!("{temp}/enable"), approval(&staged))
            .await,
    )
    .await;
    assert_eq!(enabled["has_tools"], true);
    assert_eq!(enabled["tools_authorized"], false);
    let snapshot = json!({"stage_id":enabled["snapshot_id"],"digest":enabled["digest"]});
    let snapshot_uuid: uuid::Uuid = enabled["snapshot_id"].as_str().unwrap().parse().unwrap();
    let qualified_echo = format!(
        "temporary-{}:worker-echo/fixture/echo@v1",
        snapshot_uuid.simple()
    );
    let pre_grant = format!(
        r#"
assert '{qualified_echo}' not in tools()
assert 'skill_tool_search' not in tools() and 'skill_tool_call' not in tools()
try:
    await skill_tool_call(tool_name='{qualified_echo}', args={{'label':'not-authorized'}})
    assert False, 'the qualified name is not a grant'
except NameError:
    pass
'owned-pre-grant-denial'
"#
    );
    // End the current turn before activation can influence the next run's catalog.
    reply_tx.send(json!({"choices":[{"index":0,"delta":{"content":"Fixture source checks finished."},"finish_reason":"stop"}]})).unwrap();
    send(&daemon, &commands, "pre-grant").await;
    take(&mut provider_rx, "pre-grant provider request").await;
    reply_tx
        .send(tool_response(
            "pre-grant-call",
            "python",
            json!({"code":pre_grant}),
        ))
        .unwrap();
    let request = take(&mut provider_rx, "pre-grant result did not return").await;
    assert_python_result(&request, "pre-grant-call", "owned-pre-grant-denial");
    let granted = value(
        daemon
            .post_json(&format!("{temp}/tools"), snapshot.clone())
            .await,
    )
    .await;
    assert_eq!(granted["tools_authorized"], true);
    reply_tx.send(json!({"choices":[{"index":0,"delta":{"content":"Fixture pre-grant checks finished."},"finish_reason":"stop"}]})).unwrap();

    send(&daemon, &commands, "post-grant").await;
    let request = take(&mut provider_rx, "post-grant provider request").await;
    assert!(request["messages"]
        .to_string()
        .contains("Echo instructions V1"));
    assert!(!request["tools"].to_string().contains(&qualified_echo));
    assert!(!request["tools"].to_string().contains("skill_tool_call"));
    let code = format!(
        r#"
assert '{qualified_echo}' not in tools()
s = await skill_tool_search(query='echo')
assert [t['tool_name'] for t in s['data']['tools']] == ['{qualified_echo}'], s
assert s['data']['tools'][0]['input_schema']['properties']['label']['type'] == 'string'
a = await skill_tool_call(tool_name='{qualified_echo}', args={{'label':'owned-echo-value'}})
assert a['data'] == {{'label':'owned-echo-value'}}, a
'owned-authorized-echo'
"#
    );
    reply_tx
        .send(tool_response("echo-call", "python", json!({"code":code})))
        .unwrap();
    decide(
        &daemon,
        &commands,
        &mut bus,
        &qualified_echo,
        "allow_once",
        "owned-echo-value",
    )
    .await;
    let request = take(&mut provider_rx, "authorized echo result did not return").await;
    assert_python_result(&request, "echo-call", "owned-authorized-echo");
    for (call, name, args) in [
        (
            "native-helper",
            "skill_tool_call",
            json!({"tool_name":qualified_echo, "args":{"label":"must-not-run-natively"}}),
        ),
        (
            "native-qualified",
            qualified_echo.as_str(),
            json!({"label":"must-not-run-natively"}),
        ),
    ] {
        reply_tx.send(tool_response(call, name, args)).unwrap();
        let request = take(&mut provider_rx, "native denial did not return").await;
        let denial = tool_result(&request, call)["content"].as_str().unwrap();
        let notice: Value = serde_json::from_str(denial.lines().last().unwrap()).unwrap();
        assert_eq!(notice["code"], "tool_does_not_exist");
        assert_eq!(notice["affected_action"]["tool"], name);
        assert_eq!(notice["affected_action"]["tool_call_id"], call);
        assert!(!denial.contains("must-not-run-natively"), "{denial}");
    }
    reply_tx.send(json!({"choices":[{"index":0,"delta":{"content":"Fixture tool checks finished."},"finish_reason":"stop"}]})).unwrap();

    // Saving never rereads the source. Tracked update instead follows the stored
    // workspace selector and reviews a fresh revision; neither is remote HTTPS.
    let snapshot_files = file_tree(&echo);
    write(&echo.join("SKILL.md"), MANIFEST.replace("V1", "V2"));
    fs::remove_file(echo.join("references/obsolete.md")).unwrap();
    fs::remove_dir(echo.join("references")).unwrap();
    let upstream_files = file_tree(&echo);
    let save = value(
        daemon
            .post_json(&format!("{temp}/stage-save"), snapshot.clone())
            .await,
    )
    .await;
    let saved_pack = root.join(".refact/skills/worker-echo");
    assert!(!saved_pack.exists());
    let saved = value(
        daemon
            .post_json(&format!("{temp}/save"), approval(&save))
            .await,
    )
    .await;
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["revision"], enabled["revision"]);
    assert_eq!(saved["tools_authorized"], true);
    let saved_tree = file_tree(&saved_pack);
    let mut saved_files = saved_tree.clone();
    let baseline: Value = serde_json::from_slice(&saved_files.remove(RECEIPT).unwrap()).unwrap();
    assert_eq!(saved_files, snapshot_files);
    assert_eq!(
        baseline["requested"],
        json!({"kind":"workspace", "root":dunce::canonicalize(root).unwrap(), "path":"packs/worker-echo"})
    );
    assert_eq!(
        baseline["resolved"],
        json!({"kind":"snapshot", "source_digest":enabled["revision"]})
    );
    assert!(baseline["installed_at_ms"].is_u64(), "{baseline}");
    assert!(baseline["tree_digest"].is_string(), "{baseline}");

    // Restart the actual daemon/worker, retaining the same project, HOME and
    // provider. The whole installed tree, including receipt bytes, is durable.
    drop(bus);
    daemon.shutdown().await;
    let daemon = DaemonProcess::start_with_extra_env(&dirs, &env).await;
    let reopened = open_project(&daemon, root).await;
    assert_eq!(reopened["project_id"], project_id);
    assert_project_worker_ready(&daemon, project_id).await;
    assert_eq!(file_tree(&saved_pack), saved_tree);

    let fresh = value(daemon.post_json(&format!("{api}/chats"), json!({
        "client_request_id":"owned-skills-restarted", "seed":{"model":"localstub/fixture","code_mode_enabled":true}
    })).await).await;
    let fresh_id = fresh["chat_id"].as_str().unwrap();
    assert_ne!(fresh_id, id);
    let fresh_temp = format!("{api}/skills/temporary/{fresh_id}");
    assert_eq!(value(daemon.get(&fresh_temp).await).await, json!([]));
    assert_eq!(
        daemon
            .post_json(&format!("{fresh_temp}/tools"), snapshot)
            .await
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    let fresh_commands = format!("{api}/chats/{fresh_id}/commands");
    send(&daemon, &fresh_commands, "post-restart-isolation").await;
    let request = take(&mut provider_rx, "fresh chat provider request").await;
    assert!(!request["messages"]
        .to_string()
        .contains("Echo instructions V1"));
    assert!(!request["tools"].to_string().contains(&qualified_echo));
    // Reuse the pre-grant probe: the old fully qualified name and both helper
    // functions are absent, and an attempted call fails before any approval.
    reply_tx
        .send(tool_response(
            "post-restart-call",
            "python",
            json!({"code":pre_grant}),
        ))
        .unwrap();
    let request = take(
        &mut provider_rx,
        "fresh chat isolation result did not return",
    )
    .await;
    assert_python_result(&request, "post-restart-call", "owned-pre-grant-denial");
    reply_tx.send(json!({"choices":[{"index":0,"delta":{"content":"Fixture restart checks finished."},"finish_reason":"stop"}]})).unwrap();

    let update = format!("{api}/skills/update");
    let mut updated = None;
    for confirmed in [false, true] {
        // This request names only the installed skill, not a source locator.
        let plan = value(
            daemon
                .post_json(
                    &format!("{update}/stage"),
                    json!({"skill_id":"worker-echo","scope":"local"}),
                )
                .await,
        )
        .await;
        assert_eq!(plan["status"], "update_available", "{plan}");
        let review = &plan["review"];
        assert_eq!(
            review["installed_revision"], baseline["resolved"],
            "{review}"
        );
        let new_revision = review["provenance"]["revision"].as_str().unwrap();
        assert_ne!(new_revision, enabled["revision"]);
        assert_eq!(review["change"]["changedFiles"], json!(["SKILL.md"]));
        assert!(
            review["change"]["removedFiles"]
                .as_array()
                .unwrap()
                .contains(&json!("references/obsolete.md")),
            "{review}"
        );
        assert_eq!(file_tree(&saved_pack), saved_tree);
        let mut decision = approval(&plan);
        decision["confirmed"] = json!(confirmed);
        let outcome = value(
            daemon
                .post_json(&format!("{update}/decide"), decision)
                .await,
        )
        .await;
        if confirmed {
            assert_eq!(outcome["status"], "updated", "{outcome}");
            let mut updated_files = file_tree(&saved_pack);
            let receipt: Value =
                serde_json::from_slice(&updated_files.remove(RECEIPT).unwrap()).unwrap();
            assert_eq!(updated_files, upstream_files);
            assert_eq!(
                receipt["resolved"],
                json!({"kind":"snapshot", "source_digest":new_revision})
            );
            updated = Some(receipt);
        } else {
            assert_eq!(outcome["status"], "cancelled", "{outcome}");
            assert_eq!(file_tree(&saved_pack), saved_tree);
        }
    }
    let updated = updated.unwrap();
    assert_eq!(updated["requested"], baseline["requested"]);
    assert_eq!(updated["installed_at_ms"], baseline["installed_at_ms"]);
    assert_ne!(updated["tree_digest"], baseline["tree_digest"]);
    assert!(
        search_rx.try_recv().is_err(),
        "only the exact ordinary query should reach SearXNG"
    );
    daemon.shutdown().await;
    server.abort();
}
