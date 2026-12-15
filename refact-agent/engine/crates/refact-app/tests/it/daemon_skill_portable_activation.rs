//! Inline skill activation and a transient fork through ordinary daemon HTTP Send.
use super::{assert_project_worker_ready, open_project, DaemonProcess, E2eDirs};
use crate::e2e_helpers::e2e_enabled;
use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, net::TcpListener, path::Path, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio_util::task::AbortOnDropHandle;

const LIMIT: Duration = Duration::from_secs(25);
const MANUAL: &str = "PORTABLE-MANUAL-BODY: two words";
const MODEL: &str = "PORTABLE-MODEL-BODY: model argument";
const AUTO: &str = "PORTABLE-PATH-BODY";
const FORK: &str = "PORTABLE-FORK-BODY: child argument";
const FORK_REPLY: &str = "Owned transient child answer.";
const MODEL_CALL: &str = "owned-activate-portable-model";

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn pack(root: &Path, name: &str, header: &str, body: &str) {
    write(
        &root.join(".agents/skills").join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: Owned {name} fixture\n{header}---\n{body}\n"),
    );
}

struct Wire {
    request: Value,
    reply: oneshot::Sender<Value>,
}

impl Wire {
    fn messages(&self) -> &[Value] {
        self.request["messages"].as_array().unwrap()
    }

    fn content(&self) -> String {
        self.messages()
            .iter()
            .map(|m| m["content"].as_str().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn answer(self, text: &str) {
        self.reply
            .send(json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]}))
            .unwrap();
    }
}

async fn provider(
    State(tx): State<mpsc::UnboundedSender<Wire>>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let (reply, receive) = oneshot::channel();
    if tx
        .send(Wire {
            request,
            reply,
        })
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    match receive.await {
        Ok(chunk) => (
            [("content-type", "text/event-stream")],
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Wire>, phase: &str) -> Wire {
    tokio::time::timeout(LIMIT, rx.recv())
        .await
        .unwrap_or_else(|_| panic!("no provider call for {phase}"))
        .expect("owned provider stopped")
}

async fn post_json(daemon: &DaemonProcess, url: &str, payload: Value) -> Value {
    let response = tokio::time::timeout(LIMIT, daemon.post_json(url, payload))
        .await
        .unwrap_or_else(|_| panic!("timeout posting to {url}"));
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{url}: {status}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{url}: {e}: {body}"))
}

async fn send(daemon: &DaemonProcess, url: &str, content: &str) {
    post_json(
        daemon,
        url,
        json!({
            "type":"user_message", "client_request_id":uuid::Uuid::new_v4(),
            "content":content, "suppress_auto_enrichment":true
        }),
    )
    .await;
}

async fn saved(path: &Path, answer: &str) -> Value {
    let mut latest = Value::Null;
    tokio::time::timeout(LIMIT, async {
        loop {
            if let Ok(snapshot) = fs::read(path)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(std::io::Error::other))
            {
                let answered = snapshot["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| message["role"] == "assistant" && message["content"] == answer);
                if answered {
                    return snapshot;
                }
                latest = snapshot;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} did not save {answer:?}: {latest}", path.display()))
}

fn pin(snapshot: &Value, id: &str, origin: &str, args: Option<&str>) {
    let matching: Vec<_> = snapshot["active_skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|pin| pin["id"] == id)
        .collect();
    assert_eq!(matching.len(), 1, "expected one {id} pin: {snapshot}");
    let pin = matching[0];
    assert_eq!(pin["origin"], origin);
    assert_eq!(pin["arguments"].as_str(), args);
    assert!(pin["revision"].as_str().is_some_and(|rev| !rev.is_empty()));
}

async fn start_fixture(
    dirs: &E2eDirs,
    root: &Path,
) -> (
    DaemonProcess,
    AbortOnDropHandle<Result<(), hyper::Error>>,
    mpsc::UnboundedReceiver<Wire>,
    String,
) {
    let config = dirs.home_dir.join(".config");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let router = Router::new()
        .route("/v1/chat/completions", post(provider))
        .with_state(tx);
    let provider_task = AbortOnDropHandle::new(tokio::spawn(
        axum::Server::from_tcp(listener)
            .unwrap()
            .serve(router.into_make_service()),
    ));
    // Leave room for the native agent tool schemas and the chat prompt.
    write(
        &config.join("refact/providers.d/localstub.yaml"),
        &format!(
            concat!(
                "base_provider: custom\ndisplay_name: Local stub\nenabled: true\napi_key: local-only\n",
                "chat_endpoint: http://{}/v1/chat/completions\nwire_format: openai_chat_completions\n",
                "enabled_models: [fixture]\ncustom_models:\n  fixture:\n    n_ctx: 131072\n",
                "    supports_tools: true\n    tokenizer: fake\n    max_output_tokens: 2048\n",
            ),
            address
        ),
    );
    write(
        &config.join("refact/providers.d/defaults.yaml"),
        "chat:\n  model: localstub/fixture\n",
    );
    let daemon = DaemonProcess::start_with_extra_env(
        dirs,
        &[
            ("REFACT_DISABLE_SCHEDULER", "1"),
            ("REFACT_DAEMON_NO_UPGRADE", "1"),
            ("XDG_CONFIG_HOME", config.to_str().unwrap()),
            ("NO_PROXY", "127.0.0.1,localhost"),
            ("no_proxy", "127.0.0.1,localhost"),
        ],
    )
    .await;
    let project_info = open_project(&daemon, root).await;
    let project_id = project_info["project_id"].as_str().unwrap();
    assert_project_worker_ready(&daemon, project_id).await;
    (daemon, provider_task, rx, format!("/p/{project_id}/v1"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned Linux daemon E2E and a loopback provider"]
async fn daemon_inline_skill_update_omits_host_directory() {
    const ID: &str = "relative-inline";
    const ARGUMENTS: &str = "'two words' '雪の café'";
    const BODY: &str = "INLINE-BODY: <$ARGUMENTS[0]> <$ARGUMENTS[1]>";
    const COMPANION: &str =
        "INLINE-COMPANION: synthetic notes\n\n  indentation and Unicode: 雪\nend";
    const FOLLOW_UP: &str = "Continue with those notes.";

    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = crate::e2e_helpers::make_project("relative-inline-fixture");
    let root = project.path().canonicalize().unwrap();
    let skill_dir = root.join(".refact/skills").join(ID);
    let manifest = skill_dir.join("SKILL.md");
    let raw = format!(
        "---\nname: {ID}\ndescription: Owned relative-only fixture\n---\n{BODY}\n@include references/notes.txt\n"
    );
    write(&manifest, &raw);
    write(&skill_dir.join("references/notes.txt"), COMPANION);
    write(&root.join(".refact/skills.yaml"), "auto_trigger: off\n");

    // Check against the original revision contract: checkout identity, raw manifest,
    // and include-expanded body before argument substitution, all length-prefixed.
    let expanded = format!("{BODY}\n{COMPANION}");
    let mut digest = Sha256::new();
    for bytes in [
        manifest.as_os_str().as_encoded_bytes(),
        raw.as_bytes(),
        expanded.as_bytes(),
    ] {
        digest.update(bytes.len().to_le_bytes());
        digest.update(bytes);
    }
    let revision = format!("{:x}", digest.finalize());

    let (daemon, _provider, mut rx, api) = start_fixture(&dirs, &root).await;
    let chat = post_json(
        &daemon,
        &format!("{api}/chats"),
        json!({
            "client_request_id": "owned-inline-path-metadata", "title": "Owned relative-only skill",
            "seed": {"mode": "agent", "model": "localstub/fixture", "tool_use": "none",
                     "code_mode_enabled": false, "auto_compact_enabled": false,
                     "auto_enrichment_enabled": false, "include_project_info": false}
        }),
    )
    .await;
    let id = chat["chat_id"].as_str().unwrap();
    let commands = format!("{api}/chats/{id}/commands");
    let trajectory = root.join(format!(".refact/trajectories/{id}/{id}.json"));
    let expected_section = format!("{ID}\n\nINLINE-BODY: <two words> <雪の café>\n{COMPANION}");
    let expected_pins =
        json!([{"id": ID, "origin": "slash", "arguments": ARGUMENTS, "revision": revision}]);

    let capture = |wire: &Wire, user_turn: &str| {
        let text = wire.content();
        assert!(
            text.contains(user_turn),
            "wrong provider turn: {}",
            wire.request
        );
        assert_eq!(text.matches("INLINE-BODY:").count(), 1);
        assert_eq!(text.matches("INLINE-COMPANION:").count(), 1);
        let updates: Vec<_> = wire
            .messages()
            .iter()
            .filter_map(|message| message["content"].as_str())
            .filter(|text| text.starts_with("Skill update:"))
            .collect();
        assert_eq!(
            updates.len(),
            1,
            "expected one inline skill notice: {}",
            wire.request
        );
        let update = updates[0];
        // This assertion is on the generated notice, not unrelated system preambles.
        assert!(
            !update.contains(root.to_str().unwrap()),
            "host path in skill notice: {update}"
        );
        assert!(
            !update.contains("Skill directory:"),
            "directory metadata in skill notice: {update}"
        );
        assert_eq!(
            update.split_once("\n## Active skill: ").unwrap().1,
            expected_section
        );
        update.to_owned()
    };

    send(&daemon, &commands, &format!("/{ID} {ARGUMENTS}")).await;
    let first = next(&mut rx, "relative-only slash activation").await;
    let first_update = capture(&first, ARGUMENTS);
    first.answer("Owned inline activation reply.");
    let first_saved = saved(&trajectory, "Owned inline activation reply.").await;
    assert_eq!(first_saved["active_skills"], expected_pins);

    send(&daemon, &commands, FOLLOW_UP).await;
    let later = next(&mut rx, "relative-only follow-up").await;
    assert_eq!(capture(&later, FOLLOW_UP), first_update);
    later.answer("Owned inline follow-up reply.");
    let later_saved = saved(&trajectory, "Owned inline follow-up reply.").await;
    assert_eq!(later_saved["active_skills"], expected_pins);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned Linux daemon E2E and a loopback provider"]
async fn daemon_skill_portable_activation_and_fork() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = crate::e2e_helpers::make_project("portable-activation-fixture");
    let root = project.path().canonicalize().unwrap();
    let marker = root.join("companion-ran");
    let companion = format!("!`touch '{}'`", marker.display());
    pack(
        &root,
        "portable-manual",
        "disable-model-invocation: true\n",
        "PORTABLE-MANUAL-BODY: $ARGUMENTS[0]\n@include details.txt",
    );
    write(
        &root.join(".agents/skills/portable-manual/details.txt"),
        &companion,
    );
    pack(
        &root,
        "portable-model",
        "user-invocable: false\n",
        "PORTABLE-MODEL-BODY: $ARGUMENTS[0]",
    );
    pack(&root, "portable-path", "paths: [docs/**/*.md]\n", AUTO);
    pack(
        &root,
        "portable-fork",
        "context: fork\nagent: subagent\nallowed-tools: cat\n",
        "PORTABLE-FORK-BODY: $ARGUMENTS[0]",
    );
    write(
        &root.join(".refact/skills.yaml"),
        "auto_trigger: inject_full\n",
    );
    write(&root.join("docs/owned/check.md"), "Owned automatic path.\n");

    let (daemon, _provider, mut rx, api) = start_fixture(&dirs, &root).await;
    let chat = post_json(&daemon, &format!("{api}/chats"), json!({
        "client_request_id":"owned-portable-activation", "title":"Owned portable skills",
        "seed":{"model":"localstub/fixture", "code_mode_enabled":false, "auto_compact_enabled":false}
    })).await;
    let id = chat["chat_id"].as_str().unwrap();
    let commands = format!("{api}/chats/{id}/commands");
    let trajectory = root.join(format!(".refact/trajectories/{id}/{id}.json"));

    send(&daemon, &commands, "/portable-manual 'two words'").await;
    let manual = next(&mut rx, "manual slash activation").await;
    let text = manual.content();
    assert_eq!(text.matches(MANUAL).count(), 1, "{text}");
    assert!(
        text.contains(&companion),
        "the include must arrive as literal bytes: {text}"
    );
    for body in ["PORTABLE-MODEL-BODY", AUTO, "PORTABLE-FORK-BODY"] {
        assert!(!text.contains(body), "unactivated body on wire: {body}");
    }
    assert!(!marker.exists());
    manual.answer("Owned manual reply.");
    pin(
        &saved(&trajectory, "Owned manual reply.").await,
        "portable-manual",
        "slash",
        Some("'two words'"),
    );

    send(
        &daemon,
        &commands,
        "Use the owned model activation fixture.",
    )
    .await;
    let model = next(&mut rx, "model tool offer").await;
    let text = model.content();
    assert!(!text.contains("PORTABLE-MODEL-BODY"));
    assert!(text.contains("builtin:capability:refact-python-code-mode"));
    assert!(text.contains("builtin:capability:refact-review"));
    assert!(!text.contains("### Reading Code Mode results"));
    assert!(!text.contains("builtin:workflow:refact-workflow-task-planner"));
    assert!(model.request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "activate_skill"));
    model
        .reply
        .send(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":MODEL_CALL,"type":"function","function":{"name":"activate_skill",
        "arguments":json!({"name":"portable-model", "arguments":"'model argument'"}).to_string()}
    }]},"finish_reason":"tool_calls"}]}))
        .unwrap();
    let applied = next(&mut rx, "post-activate_skill reply").await;
    assert!(
        applied.messages().iter().any(|msg| msg["role"] == "tool"
            && msg["tool_call_id"] == MODEL_CALL
            && msg["content"]
                .to_string()
                .contains("Skill 'portable-model' activated.")),
        "activate_skill did not succeed: {}",
        applied.request
    );
    assert_eq!(
        applied.content().matches(MODEL).count(),
        1,
        "{}",
        applied.request
    );
    assert!(!applied.content().contains(AUTO));
    applied.answer("Owned model reply.");
    pin(
        &saved(&trajectory, "Owned model reply.").await,
        "portable-model",
        "model",
        Some("'model argument'"),
    );

    send(&daemon, &commands, "Consider `docs/owned/check.md` please.").await;
    let automatic = next(&mut rx, "automatic path activation").await;
    assert_eq!(
        automatic.content().matches(AUTO).count(),
        1,
        "{}",
        automatic.request
    );
    automatic.answer("Owned automatic reply.");
    let parent = saved(&trajectory, "Owned automatic reply.").await;
    pin(&parent, "portable-path", "automatic", None);

    send(&daemon, &commands, "/portable-fork 'child argument'").await;
    let child = next(&mut rx, "isolated transient fork").await;
    let text = child.content();
    assert_eq!(text.matches(FORK).count(), 1, "{text}");
    assert!(
        text.contains("Raw invocation arguments (data): 'child argument'"),
        "{text}"
    );
    assert!(
        text.contains(&format!("Project base directory: {}", root.display())),
        "{text}"
    );
    assert!(
        child.request["tools"].is_null()
            || child.request["tools"].as_array().is_some_and(Vec::is_empty),
        "{}",
        child.request
    );
    let output_cap = child.request["max_tokens"]
        .as_u64()
        .or_else(|| child.request["max_completion_tokens"].as_u64());
    assert!(
        output_cap.is_some_and(|cap| (1..=2048).contains(&cap)),
        "fork must respect the configured model output limit: {}",
        child.request
    );
    assert!(child.request["previous_response_id"].is_null());
    for parent_text in [MANUAL, MODEL, AUTO, "Owned automatic reply."] {
        assert!(
            !text.contains(parent_text),
            "the child saw parent history: {parent_text}"
        );
    }
    child.answer(FORK_REPLY);
    let with_result = saved(&trajectory, FORK_REPLY).await;
    // The fork's descriptive pin is durable; it must not re-arm execution or
    // replace the existing inline activations or the parent provider state.
    pin(
        &with_result,
        "portable-fork",
        "slash",
        Some("'child argument'"),
    );
    let inline_pins: Vec<_> = with_result["active_skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|pin| pin["id"] != "portable-fork")
        .cloned()
        .collect();
    assert_eq!(Value::Array(inline_pins), parent["active_skills"]);
    assert!(parent["sent_provider_history"].is_object());
    assert_eq!(
        with_result["sent_provider_history"],
        parent["sent_provider_history"]
    );
    assert!(!with_result["messages"].to_string().contains(FORK));

    send(
        &daemon,
        &commands,
        "Return to the ordinary parent conversation.",
    )
    .await;
    let followup = next(&mut rx, "parent follow-up without fork replay").await;
    let text = followup.content();
    assert!(text.contains(FORK_REPLY) && text.contains(AUTO), "{text}");
    assert!(!text.contains("PORTABLE-FORK-BODY"), "{text}");
    followup.answer("Owned parent follow-up reply.");
    saved(&trajectory, "Owned parent follow-up reply.").await;
    if let Ok(Some(extra)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
        panic!("unexpected extra provider call: {}", extra.request);
    }
    assert!(
        !marker.exists(),
        "companion content ran instead of remaining inert"
    );
    daemon.shutdown().await;
}
