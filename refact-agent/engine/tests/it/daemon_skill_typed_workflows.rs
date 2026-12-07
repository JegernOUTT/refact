//! Typed create and send through a disposable daemon and a scripted loopback provider.
use super::*;
use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};

const REVIEW: &str = "You run a code review beside a visual Review workspace";
const PLANNER: &str = "Always begin with `board_get()`.";
const SHADOW: &str = "OWNED SAME-NAME SHADOW MUST NOT REACH PROVIDER";
const LIMIT: Duration = Duration::from_secs(25);

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn disk(path: &Path) -> Result<Value, String> {
    fs::read(path)
        .map_err(|e| format!("{}: {e}", path.display()))
        .and_then(|bytes| {
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
        })
}

async fn http(response: reqwest::Response) -> Value {
    let status = response.status();
    let url = response.url().clone();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{url}: {status}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{url}: {e}: {body}"))
}

struct Wire {
    request: Value,
    at_arrival: Result<Value, String>,
    reply: oneshot::Sender<Option<Value>>,
}

type ProviderState = (Arc<Mutex<PathBuf>>, mpsc::UnboundedSender<Wire>);

async fn provider(
    State((path, tx)): State<ProviderState>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    // Sample before notifying the test or sending a response, not after a save poll.
    let at_arrival = disk(&path.lock().unwrap());
    let (reply, receive) = oneshot::channel();
    tx.send(Wire {
        request,
        at_arrival,
        reply,
    })
    .ok();
    match receive.await {
        Ok(Some(chunk)) => (
            [("content-type", "text/event-stream")],
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [("retry-after", "0")],
            "owned transient failure",
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn next(
    rx: &mut mpsc::UnboundedReceiver<Wire>,
    phase: &str,
    prompt: &str,
    user: &str,
) -> Wire {
    let wire = tokio::time::timeout(LIMIT, rx.recv())
        .await
        .unwrap_or_else(|_| panic!("no provider request for {phase}: {user}"))
        .unwrap();
    let messages = wire.request["messages"].as_array().unwrap();
    let content = |m: &Value| m["content"].to_string();
    assert_eq!(
        messages
            .iter()
            .map(|m| content(m).matches(prompt).count())
            .sum::<usize>(),
        1,
        "wrong preamble count for {user}: {messages:?}"
    );
    assert_eq!(messages[0]["role"], "system");
    let (context, mode_context) = messages
        .iter()
        .enumerate()
        .find(|(_, m)| content(m).contains(prompt))
        .unwrap();
    assert_eq!(mode_context["role"], "user");
    assert!(context > 0);
    assert!(messages[context + 1..]
        .iter()
        .any(|m| m["role"] == "user" && m["content"] == user));
    assert!(!wire.request.to_string().contains(SHADOW));
    for workflow in ["refact-workflow-review", "refact-workflow-task-planner"] {
        assert!(!messages.iter().any(|m| {
            let text = content(m);
            text.contains(&format!("## Active skill: builtin:workflow:{workflow}"))
                || text.contains(&format!("- **{workflow}**:"))
                || text.contains(&format!("- **builtin:workflow:{workflow}**:"))
        }));
    }
    assert_eq!(
        messages
            .iter()
            .filter(|m| m["role"] == "user" && m["content"] == user)
            .count(),
        1,
        "wrong user turn for {user}: {messages:?}"
    );
    wire
}

fn done(wire: Wire, text: &str) {
    wire.reply
        .send(Some(
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]}),
        ))
        .unwrap();
}

fn startup_pin(snapshot: &Value, workflow: &str) -> Value {
    let pins = snapshot["active_skills"]
        .as_array()
        .expect("durable startup pins");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(
        pins[0]["id"],
        format!("builtin:workflow:refact-workflow-{workflow}")
    );
    assert_eq!(pins[0]["origin"], "builtin_startup");
    assert!(pins[0]["revision"]
        .as_str()
        .is_some_and(|rev| !rev.is_empty()));
    pins[0].clone()
}

fn messages(snapshot: &Value) -> &[Value] {
    snapshot["messages"].as_array().unwrap()
}

fn event<'a>(snapshot: &'a Value, source: &str) -> &'a Value {
    let mut matches = messages(snapshot)
        .iter()
        .filter(|msg| msg["event"]["source"] == source);
    let single = matches
        .next()
        .unwrap_or_else(|| panic!("missing {source} in {snapshot}"));
    assert!(matches.next().is_none(), "replayed {source} in {snapshot}");
    assert!(single["message_id"].is_string());
    single
}

async fn saved(path: &Path, assistant: &str, recovered: bool) -> Value {
    let mut last = None;
    tokio::time::timeout(LIMIT, async {
        loop {
            if let Ok(snapshot) = disk(path) {
                let reply = messages(&snapshot)
                    .iter()
                    .any(|m| m["role"] == "assistant" && m["content"] == assistant);
                if reply && (!recovered || snapshot["recovery"]["state"] == "succeeded") {
                    return snapshot;
                }
                last = Some(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{}: did not save {assistant}: {last:?}", path.display()))
}

async fn send(daemon: &DaemonProcess, commands: &str, content: &str) {
    http(daemon.post_json(commands, json!({
        "type":"user_message", "client_request_id":uuid::Uuid::new_v4(), "content":content,
        "suppress_auto_enrichment":true
    })).await).await;
}

async fn reopen(daemon: &DaemonProcess, project_id: &str, chat_id: &str) -> TestBus {
    // Subscribing observes an open session; it does not load a saved trajectory.
    let opened = http(
        daemon
            .post_json(
                &format!("/p/{project_id}/v1/chats/{chat_id}/commands"),
                json!({"type":"open_chat", "client_request_id":uuid::Uuid::new_v4()}),
            )
            .await,
    )
    .await;
    assert_eq!(opened["status"], "existing");
    assert!(opened.get("worker_custody").is_none());
    let mut bus = daemon.project_bus(project_id).await;
    bus.replace(&[(
        Topic::ChatThread,
        Scope::Project {
            project_id: project_id.into(),
            chat_id: Some(chat_id.into()),
            resource_id: None,
            variant: None,
        },
    )])
    .await
    .unwrap();
    snapshot_where(&mut bus, Topic::ChatThread, LIMIT, |v| {
        v["type"] == "snapshot"
    })
    .await;
    bus
}

async fn start(dirs: &E2eDirs, config: &Path, root: &Path) -> (DaemonProcess, String) {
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
    let opened = open_project(&daemon, root).await;
    let project_id = opened["project_id"].as_str().unwrap().to_owned();
    assert_project_worker_ready(&daemon, &project_id).await;
    (daemon, project_id)
}

fn comparison(root: &Path) -> (git2::Oid, git2::Oid) {
    let repo = git2::Repository::init(root).unwrap();
    let signature = git2::Signature::now("Owned fixture", "fixture@localhost").unwrap();
    let mut parent = None;
    for body in [b"before\n".as_slice(), b"after\n".as_slice()] {
        let mut builder = repo.treebuilder(None).unwrap();
        builder
            .insert("README.md", repo.blob(body).unwrap(), 0o100644)
            .unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let parents: Vec<_> = parent.iter().collect();
        let commit = repo
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "owned fixture",
                &tree,
                &parents,
            )
            .unwrap();
        if parent.is_some() {
            repo.checkout_head(Some(git2::build::CheckoutBuilder::new().force()))
                .unwrap();
            return (parent.unwrap().id(), commit);
        }
        parent = Some(repo.find_commit(commit).unwrap());
    }
    unreachable!()
}

fn review_binding(root: &Path, id: &str) -> (String, u64, String) {
    let review = refact_review_core::ReviewStore::open(root)
        .unwrap()
        .get_for_chat(id)
        .unwrap()
        .expect("local review_open bound this chat");
    assert_eq!(review.owner_chat_id, id);
    (
        review.id,
        review.revision,
        review.current_candidate_id.unwrap(),
    )
}

fn board(path: &Path) -> Value {
    serde_yaml::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn hook_count(path: &Path, id: &str) -> usize {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == id)
        .count()
}

async fn quiet(rx: &mut mpsc::UnboundedReceiver<Wire>) {
    if let Ok(Some(unexpected)) = tokio::time::timeout(Duration::from_millis(350), rx.recv()).await
    {
        panic!("unexpected provider request: {}", unexpected.request);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires owned Linux daemon E2E and a loopback provider"]
async fn daemon_skill_typed_workflows() {
    assert!(e2e_enabled());
    let dirs = E2eDirs::new();
    dirs.write_daemon_config(1800);
    let project = make_project("typed-workflow-fixture");
    let root = project.path().canonicalize().unwrap();
    let (base, head) = comparison(&root);
    let config = dirs.home_dir.join(".config");
    let hook_log = dirs.home_dir.join("session-starts.log");
    write(&config.join("refact/hooks.yaml"), &json!({"hooks":{"SessionStart":[{"hooks":[{
        "type":"command", "command":format!("printf '%s\\n' \"$REFACT_SESSION_ID\" >> '{}'", hook_log.display())
    }]}]}}).to_string());
    write(&root.join(".refact/skills.yaml"), "auto_trigger: off\n");
    write(
        &root.join(".refact/coordination.yaml"),
        concat!(
            "recovery_auto_retry_enabled: true\nrecovery_max_retries: 1\n",
            "recovery_delay_ms: 0\nrecovery_total_timeout_ms: 20000\n"
        ),
    );
    for workflow in ["review", "task-planner"] {
        let name = format!("refact-workflow-{workflow}");
        write(
            &root.join(".refact/skills").join(&name).join("SKILL.md"),
            &format!("---\nname: {name}\ndescription: {SHADOW}\n---\n{SHADOW}\n"),
        );
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let observed_path = Arc::new(Mutex::new(PathBuf::new()));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let router = Router::new()
        .route("/v1/chat/completions", post(provider))
        .with_state((observed_path.clone(), tx));
    let server = tokio::spawn(
        axum::Server::from_tcp(listener)
            .unwrap()
            .serve(router.into_make_service()),
    );
    write(
        &config.join("refact/providers.d/localstub.yaml"),
        &format!(
            concat!(
        "base_provider: custom\ndisplay_name: Local stub\nenabled: true\napi_key: local-only\n",
        "chat_endpoint: http://{}/v1/chat/completions\nwire_format: openai_chat_completions\n",
        "enabled_models: [fixture]\ncustom_models:\n  fixture:\n    n_ctx: 32768\n",
        "    supports_tools: true\n    max_output_tokens: 2048\n"
    ),
            address
        ),
    );
    write(
        &config.join("refact/providers.d/defaults.yaml"),
        "chat:\n  model: localstub/fixture\n",
    );

    let (daemon, project_id) = start(&dirs, &config, &root).await;
    let api = format!("/p/{project_id}/v1");
    let review = http(
        daemon
            .post_json(
                &format!("{api}/review-chats"),
                json!({
                    "client_request_id":"create-owned-review", "title":"Owned local comparison"
                }),
            )
            .await,
    )
    .await;
    let review_id = review["chat_id"].as_str().unwrap();
    let review_path = root.join(format!(".refact/trajectories/{review_id}/{review_id}.json"));
    let review_commands = format!("{api}/chats/{review_id}/commands");
    *observed_path.lock().unwrap() = review_path.clone();
    let review_first = "Inspect the owned README comparison.";
    send(&daemon, &review_commands, review_first).await;
    let first = next(&mut rx, "Review first send", REVIEW, review_first).await;
    let review_pin = startup_pin(
        first
            .at_arrival
            .as_ref()
            .expect("Review pin at first dispatch"),
        "review",
    );
    // Bind through the normal Review tool on the first request. Exercise the 503
    // on a separate, already-bound turn: the recovery budget counts actual sends,
    // including a post-tool request, not just HTTP reattempts.
    let args = json!({"base":base.to_string(), "head":head.to_string(), "title":"Owned README comparison"});
    assert!(first.request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "review_open"));
    first
        .reply
        .send(Some(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"owned-review-open","type":"function",
        "function":{"name":"review_open","arguments":args.to_string()}
    }]},"finish_reason":"tool_calls"}]})))
        .unwrap();
    let bound_request = next(&mut rx, "Review post-tool", REVIEW, review_first).await;
    assert!(
        bound_request.request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["role"] == "tool"
                && msg["tool_call_id"] == "owned-review-open"
                && msg["content"]
                    .to_string()
                    .contains("Owned README comparison")),
        "local review_open did not bind: {}",
        bound_request.request
    );
    let binding = review_binding(&root, review_id);
    done(bound_request, "Owned Review first reply.");
    let review_opened = saved(&review_path, "Owned Review first reply.", false).await;
    let context = event(&review_opened, "review.context");
    assert_eq!(context["event"]["payload"]["id"], binding.0);
    assert_eq!(
        context["event"]["payload"]["current_candidate_id"],
        binding.2
    );
    assert!(review_opened["worktree"].is_object());
    let review_repeat = "Continue the already-bound Review before restart.";
    send(&daemon, &review_commands, review_repeat).await;
    let first = next(&mut rx, "Review already-bound send", REVIEW, review_repeat).await;
    assert_eq!(
        startup_pin(first.at_arrival.as_ref().unwrap(), "review"),
        review_pin
    );
    first.reply.send(None).unwrap();
    let retry = next(&mut rx, "Review retry", REVIEW, review_repeat).await;
    assert_eq!(
        startup_pin(retry.at_arrival.as_ref().unwrap(), "review"),
        review_pin
    );
    done(retry, "Owned Review recovered reply.");
    let review_saved = saved(&review_path, "Owned Review recovered reply.", true).await;
    assert_eq!(review_saved["recovery"]["retries_used"], 1);
    assert_eq!(
        event(&review_saved, "review.context")["message_id"],
        context["message_id"]
    );
    assert_eq!(review_saved["worktree"], review_opened["worktree"]);
    assert_eq!(review_binding(&root, review_id), binding);

    let task = http(
        daemon
            .post_json(
                &format!("{api}/tasks"),
                json!({"name":"Owned planning task"}),
            )
            .await,
    )
    .await;
    let task_id = task["id"].as_str().unwrap();
    let planner = http(
        daemon
            .post_json(&format!("{api}/tasks/{task_id}/planner-chats"), json!({}))
            .await,
    )
    .await;
    let planner_id = planner["chat_id"].as_str().unwrap();
    assert_eq!(planner["mode"], "task_planner");
    assert_eq!(planner["planner_chat_id"], planner_id);
    let task_path = root.join(format!(".refact/tasks/{task_id}"));
    let board_path = task_path.join("board.yaml");
    let initial_board = board(&board_path);
    assert_eq!(initial_board["owner_chat_id"], planner_id);
    assert_eq!(initial_board["owner_epoch"], 1);
    let planner_path = task_path.join(format!("trajectories/planner/{planner_id}.json"));
    let initial_planner = disk(&planner_path).unwrap();
    assert_eq!(initial_planner["initial_planner_creation"], "bootstrap");
    let greeting = event(&initial_planner, "task.planner_welcome");
    let planner_pin = startup_pin(&initial_planner, "task-planner");
    let planner_commands = format!("{api}/chats/{planner_id}/commands");
    // Name the conversation so unrelated generated titles never hit this provider script.
    http(daemon.post_json(&planner_commands, json!({
        "type":"set_params", "client_request_id":"name-owned-planner", "patch":{"title":"Owned Planner"}
    })).await).await;
    *observed_path.lock().unwrap() = planner_path.clone();
    let planner_first = "Plan the owned README change.";
    send(&daemon, &planner_commands, planner_first).await;
    let first = next(&mut rx, "Planner first send", PLANNER, planner_first).await;
    assert_eq!(
        startup_pin(
            first
                .at_arrival
                .as_ref()
                .expect("Planner pin at first dispatch"),
            "task-planner"
        ),
        planner_pin
    );
    assert_eq!(board(&board_path), initial_board);
    first.reply.send(None).unwrap();
    let retry = next(&mut rx, "Planner retry", PLANNER, planner_first).await;
    assert_eq!(
        startup_pin(retry.at_arrival.as_ref().unwrap(), "task-planner"),
        planner_pin
    );
    done(retry, "Owned Planner first reply.");
    let planner_saved = saved(&planner_path, "Owned Planner first reply.", true).await;
    assert_eq!(planner_saved["recovery"]["retries_used"], 1);
    assert_eq!(
        event(&planner_saved, "task.planner_welcome")["message_id"],
        greeting["message_id"]
    );
    assert_eq!(board(&board_path), initial_board);
    quiet(&mut rx).await;
    daemon.shutdown().await;
    assert_eq!(
        hook_count(&hook_log, review_id),
        1,
        "typed Review's actual SessionStart hook"
    );
    assert_eq!(
        hook_count(&hook_log, planner_id),
        0,
        "the typed Planner opens an already saved trajectory"
    );

    let (daemon, reopened_project) = start(&dirs, &config, &root).await;
    assert_eq!(project_id, reopened_project);
    let _review_bus = reopen(&daemon, &project_id, review_id).await;
    let _planner_bus = reopen(&daemon, &project_id, planner_id).await;
    quiet(&mut rx).await;
    assert_eq!(review_binding(&root, review_id), binding);
    assert_eq!(board(&board_path), initial_board);

    *observed_path.lock().unwrap() = review_path.clone();
    let user = "Continue the same owned Review.";
    send(&daemon, &review_commands, user).await;
    let followup = next(&mut rx, "Review reopened send", REVIEW, user).await;
    assert_eq!(
        startup_pin(followup.at_arrival.as_ref().unwrap(), "review"),
        review_pin
    );
    assert!(followup.request["messages"]
        .to_string()
        .contains("Owned Review first reply."));
    done(followup, "Owned Review follow-up reply.");
    let review_after = saved(&review_path, "Owned Review follow-up reply.", false).await;
    assert_eq!(
        event(&review_after, "review.context")["message_id"],
        context["message_id"]
    );
    assert_eq!(review_after["worktree"], review_saved["worktree"]);
    assert_eq!(review_binding(&root, review_id), binding);

    *observed_path.lock().unwrap() = planner_path.clone();
    let user = "Continue the same owned Planner.";
    send(&daemon, &planner_commands, user).await;
    let followup = next(&mut rx, "Planner reopened send", PLANNER, user).await;
    assert_eq!(
        startup_pin(followup.at_arrival.as_ref().unwrap(), "task-planner"),
        planner_pin
    );
    assert!(followup.request["messages"]
        .to_string()
        .contains("Owned Planner first reply."));
    done(followup, "Owned Planner follow-up reply.");
    let planner_after = saved(&planner_path, "Owned Planner follow-up reply.", false).await;
    assert_eq!(
        event(&planner_after, "task.planner_welcome")["message_id"],
        greeting["message_id"]
    );
    assert_eq!(planner_after["task_meta"], planner_saved["task_meta"]);
    assert_eq!(board(&board_path), initial_board);
    let catalog_updates = |snapshot: &Value| {
        messages(snapshot)
            .iter()
            .filter(|msg| msg["tool_call_id"] == "skill_activation_update")
            .map(|msg| {
                let body = msg["content"].as_str().unwrap();
                assert!(body.contains("## Available skills"), "{body}");
                assert!(!body.contains("## Active skill:"), "{body}");
                assert!(msg["message_id"].is_string());
                msg["message_id"].clone()
            })
            .collect::<Vec<_>>()
    };
    let mut catalog_count = 0;
    for (before, after) in [
        (&review_saved, &review_after),
        (&planner_saved, &planner_after),
    ] {
        let updates = catalog_updates(before);
        assert!(
            updates.len() <= 1,
            "duplicate catalog update before restart"
        );
        catalog_count += updates.len();
        assert_eq!(
            catalog_updates(after),
            updates,
            "reopen must not replay the catalog update"
        );
    }
    assert!(
        catalog_count > 0,
        "expected a persisted public skill catalog"
    );
    quiet(&mut rx).await;
    daemon.shutdown().await;
    assert_eq!(
        hook_count(&hook_log, review_id),
        1,
        "reopen and follow-up must not fire SessionStart again"
    );
    assert_eq!(hook_count(&hook_log, planner_id), 0);
    server.abort();
}
