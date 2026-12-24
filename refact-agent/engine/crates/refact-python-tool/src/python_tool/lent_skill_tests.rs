//! A model that follows a skill of the user's editor to the editor's MCP server.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use hyper::service::Service;
use refact_chat_api::PythonApprovalDecisionKind;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::app_state::AppState;
use crate::call_validation::ChatMessage;
use crate::chat::types::ChatSession;
use crate::tools::tool_python::tests::{call, fixture};
use crate::yaml_configs::customization_registry::get_project_registry;
use crate::yaml_configs::customization_types::ToolConfirmRule;

const CHAT: &str = "python-test";
const MODEL: &str = "test/lent-skills";
const LINT: &str = "lint_files --files a.py";
const LOOK: &str = "get_notebook_state --file_path a.ipynb";
const RUN: &str = "run_notebook_cell --file_path a.ipynb";
/// Never ends.
const WAIT: &str = "wait_cell_execution --file_path a.ipynb";
const SKILL: &str = "ide:pycharm-code-analysis";

/// Answers each request with the next reply, and ends the turn when there is none.
#[derive(Default)]
struct Model {
    replies: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<Value>>,
    done: Notify,
}

async fn reply(State(model): State<Arc<Model>>, Json(request): Json<Value>) -> Response {
    model.requests.lock().unwrap().push(request);
    let reply = model.replies.lock().unwrap().pop_front();
    let finish = if reply.is_some() {
        "tool_calls"
    } else {
        model.done.notify_one();
        "stop"
    };
    let chunk = |delta: Value, finish: Value| {
        let choice = json!({"index": 0, "delta": delta, "finish_reason": finish});
        json!({"choices": [choice]})
    };
    let first = chunk(reply.unwrap_or(json!({"content": "Done."})), Value::Null);
    let last = chunk(json!({}), json!(finish));
    let body = format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n");
    ([("content-type", "text/event-stream")], body).into_response()
}

fn tool_call(id: &str, name: &str, args: Value) -> Value {
    let function = json!({"name": name, "arguments": args.to_string()});
    let call = json!({"index": 0, "id": id, "type": "function", "function": function});
    json!({"role": "assistant", "tool_calls": [call]})
}

async fn soon<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen"))
}

fn script(command: &str) -> Value {
    json!({"code": format!(
        "r = await mcp_ide_jetbrains_air_ide_execute_tool(command={command:?})\nr['text']"
    )})
}

#[derive(Default)]
struct Ide {
    /// What it was told to run.
    commands: Mutex<Vec<String>>,
    waiting: Notify,
    cancelled: Notify,
}

async fn ide(State(ide): State<Arc<Ide>>, Json(message): Json<Value>) -> Response {
    let result = match message["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }),
        Some("tools/list") => {
            let schema = json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            });
            json!({"tools": [{"name": "execute_tool", "inputSchema": schema}]})
        }
        Some("tools/call") => {
            let command = message["params"]["arguments"]["command"].as_str().unwrap();
            ide.commands.lock().unwrap().push(command.into());
            if command == WAIT {
                ide.waiting.notify_one();
                std::future::pending::<()>().await;
            }
            json!({"content": [{"type": "text", "text": format!("did {command}")}]})
        }
        method => {
            if method == Some("notifications/cancelled") {
                ide.cancelled.notify_one();
            }
            return StatusCode::ACCEPTED.into_response();
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result})).into_response()
}

fn serve(router: Router) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = axum::Server::from_tcp(listener).unwrap();
    tokio::spawn(server.serve(router.into_make_service()));
    url
}

struct Chat {
    app: AppState,
    session: Arc<tokio::sync::Mutex<ChatSession>>,
    model: Arc<Model>,
    ide: Arc<Ide>,
    /// The path and token of the lease.
    lease: (String, Value),
    dir: tempfile::TempDir,
}

impl Chat {
    /// A chat to which an editor lends its MCP server and a skill about it.
    async fn new() -> Self {
        let (dir, app, _) = fixture().await;
        let model = Arc::<Model>::default();
        let router = Router::new()
            .route("/v1/chat/completions", post(reply))
            .with_state(model.clone());
        install_model(&app, serve(router)).await;
        let session = app.chat.sessions.committed_session(CHAT).unwrap();
        {
            let mut chat = session.lock().await;
            chat.thread.mode = "agent".into();
            chat.thread.model = MODEL.into();
            chat.thread.include_project_info = false;
            chat.add_message(crate::chat::prompts::base_system_message());
        }

        let skill = dir.path().join("lent/.agents/skills/pycharm-code-analysis");
        std::fs::create_dir_all(skill.join("reference/tools")).unwrap();
        let instructions = "---\nname: pycharm-code-analysis\n\
            description: Validate edits with IDE inspections.\nallowed-tools: execute_tool\n---\n\
            Read [lint_files](reference/tools/lint_files.md), then call `execute_tool` from the \
            `jetbrains_air_ide` MCP server.";
        std::fs::write(skill.join("SKILL.md"), instructions).unwrap();
        let reference = skill.join("reference/tools/lint_files.md");
        std::fs::write(reference, "Takes `--files`.").unwrap();
        for file in ["a.py", "a.ipynb"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        let state = Arc::<Ide>::default();
        let router = Router::new()
            .route("/mcp", post(ide))
            .with_state(state.clone());
        let server = format!("{}/mcp", serve(router));
        let leases = format!("/chats/{CHAT}/mcp-leases");
        let request = json!({
            "request_id": "r1", "client": "Fixture", "ttl_ms": 600_000, "cwd": dir.path(),
            "skill_roots": [dir.path().join("lent")],
            "servers": [{"type": "http", "name": "jetbrains_air_ide", "url": server}],
        });
        let lease = post_api(&app, &leases, request).await;
        assert_eq!(lease["servers"][0]["status"], "connected", "{lease}");
        let path = format!("{leases}/{}", lease["lease_id"].as_str().unwrap());
        Self {
            app,
            session,
            model,
            ide: state,
            lease: (path, lease["token"].clone()),
            dir,
        }
    }

    async fn release(&self) {
        let (path, token) = &self.lease;
        let released = post_api(
            &self.app,
            &format!("{path}/release"),
            json!({"token": token}),
        )
        .await;
        assert_eq!(released["revoked"], true);
    }

    async fn turn(&self, replies: impl IntoIterator<Item = Value>) {
        self.model.replies.lock().unwrap().extend(replies);
        let message = ChatMessage::new("user".into(), "Check a.py".into());
        self.session.lock().await.add_message(message);
        let turn = crate::chat::start_generation(self.app.clone(), self.session.clone());
        tokio::time::timeout(Duration::from_secs(60), turn)
            .await
            .expect("the turn did not end");
        assert_eq!(self.session.lock().await.runtime.error, None);
    }

    /// Sends a command as the GUI does.
    async fn send(&self, mut command: Value) {
        command["client_request_id"] = json!(uuid::Uuid::new_v4().to_string());
        post_api(&self.app, &format!("/chats/{CHAT}/commands"), command).await;
    }

    /// What was new in each request after the system prompt, which is the same in all modes. Checks
    /// that the rest was sent before exactly so.
    fn news(&self) -> Vec<String> {
        let requests = self.model.requests.lock().unwrap();
        let messages = |i: usize| requests[i]["messages"].as_array().unwrap();
        (0..requests.len())
            .map(|i| {
                let known = if i == 0 {
                    &messages(0)[..1]
                } else {
                    messages(i - 1)
                };
                assert!(
                    messages(i).starts_with(known),
                    "request {i} changed the past"
                );
                assert_eq!(requests[i]["tools"], requests[0]["tools"]);
                text(&messages(i)[known.len()..])
            })
            .collect()
    }

    /// Runs a script as a turn of the chat does.
    async fn python(&self, code: &str) -> Value {
        let catalog = self
            .app
            .tool_registry
            .acquire_chat_tool_catalog(
                CHAT,
                "agent",
                Some(MODEL),
                None,
                refact_runtime_api::ToolCatalogIntent::UserFacing,
                None,
            )
            .await;
        let thread = self.session.lock().await.thread.clone();
        let id = uuid::Uuid::new_v4().to_string();
        let calls = [call(&id, code, false)];
        let run = crate::chat::tools::execute_tools(
            self.app.clone(),
            &calls,
            &[],
            &thread,
            "agent",
            Some(MODEL),
            crate::chat::tools::ExecuteToolsOptions {
                catalog: Some(catalog),
                ..Default::default()
            },
        );
        let (messages, _) = tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .expect("the script did not end");
        let result = messages[0].extra.get("python");
        result
            .unwrap_or_else(|| panic!("the script did not run: {:?}", messages[0]))
            .clone()
    }

    async fn command(&self, command: &str) -> Value {
        self.python(script(command)["code"].as_str().unwrap()).await
    }

    /// Checks that a command runs only with an approval.
    async fn asks(&self, command: &str) {
        let (result, shown) = tokio::join!(self.command(command), self.reject());
        assert_eq!(result["error"]["type"], "PermissionError", "{result}");
        assert_eq!(shown, Some(format!("execute_tool {command}")));
    }

    /// Rejects the next request for an approval, and returns what it showed.
    async fn reject(&self) -> Option<String> {
        let request = async {
            loop {
                let session = self.session.lock().await;
                if let Some(request) = session.runtime.python_approvals.first() {
                    return request.clone();
                }
                drop(session);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let request = tokio::time::timeout(Duration::from_secs(60), request)
            .await
            .expect("nobody was asked");
        let approvals = &self.app.python_tool.approvals;
        approvals
            .decide(
                &self.app,
                CHAT,
                &request.request_id,
                PythonApprovalDecisionKind::Deny,
            )
            .await
            .unwrap();
        request.command
    }

    /// Gives the chat's mode a single rule for approvals.
    async fn set_rule(&self, action: &str) {
        let gcx = &self.app.gcx;
        let mut registry = get_project_registry(gcx.clone()).await.unwrap();
        let mode = registry.modes.get_mut("agent").unwrap();
        mode.tool_confirm.rules = vec![ToolConfirmRule {
            match_pattern: "mcp_ide_*".into(),
            action: action.into(),
        }];
        let root = crate::files_correction::get_project_dirs(gcx.clone())
            .await
            .remove(0);
        let cache = &gcx.project_registry_cache;
        cache.write().unwrap().insert(root, registry);
        gcx.tool_catalog_generations.advance_customization();
    }
}

async fn install_model(app: &AppState, url: String) {
    *app.gcx.privacy_policy_load.write().unwrap() = refact_privacy::PolicyLoad::default();
    let mut caps = crate::caps::CodeAssistantCaps::default();
    caps.chat_models.insert(
        MODEL.into(),
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: MODEL.into(),
                name: "lent-skills".into(),
                endpoint: format!("{url}/v1/chat/completions"),
                wire_format: crate::llm::WireFormat::OpenaiChatCompletions,
                tokenizer: "fake".into(),
                n_ctx: 131_072,
                enabled: true,
                ..Default::default()
            },
            supports_agent: true,
            supports_tools: true,
            ..Default::default()
        }),
    );
    caps.defaults.chat_default_model = MODEL.into();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), now).await;
}

async fn post_api(app: &AppState, path: &str, body: Value) -> Value {
    let router = refact_lsp::http::routers::v1::make_v1_router(app.clone());
    let mut router: Router = router.with_state(app.clone());
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = router.call(request).await.unwrap();
    let status = response.status();
    let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
    assert!(status.is_success(), "{path}: {status} {body:?}");
    serde_json::from_slice(&body).unwrap()
}

fn text(messages: &[Value]) -> String {
    let texts = messages
        .iter()
        .flat_map(|message| match &message["content"] {
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect(),
            content => Vec::from_iter(content.as_str()),
        });
    texts.collect::<Vec<_>>().join("\n")
}

/// The model loads the skill, reads a file of it, and uses the IDE as they say.
fn steps_to_the_ide() -> [Value; 3] {
    // The second name is how the instructions show the first one with Claude Code sign-in.
    let look = format!(
        "a = await mcp_ide_jetbrains_air_ide_execute_tool(command={LINT:?})\n\
         b = await ide_jetbrains_air_ide_execute_tool(command={LOOK:?})\n\
         a['text'] + ', ' + b['text']"
    );
    let file = "reference/tools/lint_files.md";
    [
        tool_call(
            "load",
            "activate_skill",
            json!({"name": "pycharm-code-analysis"}),
        ),
        tool_call(
            "read",
            "activate_skill",
            json!({"name": SKILL, "resource": file}),
        ),
        tool_call("look", "python", json!({"code": look})),
    ]
}

/// Checks what is in the news of each request, and what is not.
fn check_news(news: &[String], expected: &[(&[&str], &[&str])]) {
    assert_eq!(news.len(), expected.len(), "{news:#?}");
    for (news, (present, absent)) in news.iter().zip(expected) {
        for text in *present {
            assert!(news.contains(text), "{text:?} is not in {news}");
        }
        for text in *absent {
            assert!(!news.contains(text), "{text:?} is in {news}");
        }
    }
}

const GUIDE: [&str; 5] = [
    "Skill 'ide:pycharm-code-analysis' activated.",
    "then call `execute_tool` from the `jetbrains_air_ide` MCP server.",
    "functions of the `python` tool here, not native tools",
    "- `execute_tool` of `jetbrains_air_ide`: \
     `await mcp_ide_jetbrains_air_ide_execute_tool(...)`",
    "call the native tool `activate_skill(name=\"ide:pycharm-code-analysis\", resource=",
];

#[tokio::test]
async fn the_model_follows_a_lent_skill_to_the_ide() {
    let chat = Chat::new().await;
    let find = "found = (await skill_search(query='pycharm code analysis'))['data']['results']\n\
        rows = (await skill_diagnose(name='ide:pycharm-code-analysis'))['data']['diagnostics']\n\
        [[f['name'], f['installed_scopes'], rows[0]['source']] for f in found if f['installed']]";
    let find = tool_call("find", "python", json!({"code": find}));
    chat.turn([find].into_iter().chain(steps_to_the_ide()))
        .await;
    chat.release().await;
    let [.., look] = steps_to_the_ide();
    chat.turn([look]).await;

    check_news(
        &chat.news(),
        &[
            (
                &[
                    "## Skills lent by the user's editor",
                    "- **ide:pycharm-code-analysis**: Validate edits with IDE inspections.",
                    "No skills are active.",
                ],
                &[],
            ),
            (
                &["ide:pycharm-code-analysis", "chat", "Lent by the editor"],
                &["Skill update"],
            ),
            (&GUIDE, &[]),
            (&["Takes `--files`."], &["Skill update"]),
            (
                &["did lint_files --files a.py, did get_notebook_state"],
                &["Skill update"],
            ),
            (&["No skills are active."], &["ide:", "lent by"]),
            (
                &["the editor does not lend it to this chat now"],
                &["Skill update"],
            ),
        ],
    );
    assert_eq!(*chat.ide.commands.lock().unwrap(), [LINT, LOOK]);
}

/// Ask lets the editor's tools through, but has no skills of its own.
#[tokio::test]
async fn a_mode_without_skills_has_those_that_explain_the_lent_tools() {
    let chat = Chat::new().await;
    chat.session.lock().await.thread.mode = "ask".into();
    let own = chat.app.gcx.config_dir.join("skills/own-skill");
    std::fs::create_dir_all(&own).unwrap();
    let text = "---\nname: own-skill\ndescription: Mine\n---\nMine.";
    std::fs::write(own.join("SKILL.md"), text).unwrap();
    let others = ["builtin:capability:refact-goals", "own-skill"]
        .map(|name| tool_call(name, "activate_skill", json!({"name": name})));
    chat.turn(others.into_iter().chain(steps_to_the_ide()))
        .await;
    chat.release().await;
    let [load, ..] = steps_to_the_ide();
    chat.turn([load]).await;

    let no_others = [
        "builtin:",
        "own-skill",
        "## Available skills",
        "Related skill",
    ];
    check_news(
        &chat.news(),
        &[
            (
                &[
                    "## Skills lent by the user's editor",
                    "- **ide:pycharm-code-analysis**: Validate edits with IDE inspections.",
                    "native tool `activate_skill`",
                ],
                &no_others,
            ),
            (
                &["Only skills lent by the editor can be loaded in this chat mode"],
                &["Skill update"],
            ),
            (&["No valid pack resolved for this identity."], &no_others),
            (&GUIDE, &no_others),
            (&["Takes `--files`."], &no_others),
            (&["did lint_files --files a.py"], &no_others),
            (&["No skills are active."], &["ide:", "lent by"]),
            (&["`activate_skill` is unavailable"], &["Skill update"]),
        ],
    );
    assert_eq!(*chat.ide.commands.lock().unwrap(), [LINT, LOOK]);
}

#[tokio::test]
async fn an_ask_chat_without_an_editor_hears_nothing_of_skills() {
    let chat = Chat::new().await;
    chat.session.lock().await.thread.mode = "ask".into();
    chat.release().await;
    let native = "print('native:', 'activate_skill' in available_tools()['native'])";
    chat.turn([tool_call("native", "python", json!({"code": native}))])
        .await;
    let no_skills = ["Skill update", "activate_skill", "ide:", "lent by"];
    check_news(
        &chat.news(),
        &[
            (&["Check a.py"], &no_skills),
            (&["native: False"], &no_skills),
        ],
    );
}

#[tokio::test]
async fn help_knows_the_short_name_of_a_lent_tool() {
    let chat = Chat::new().await;
    let compare = "full = 'mcp_ide_jetbrains_air_ide_execute_tool'\n\
        short = full.removeprefix('mcp_')\n\
        [help(short) == help(full), help(short + '?') == help(full + '?'),\n \
        full in help(short), short in tools(), '\\n' + short in help()]";
    for expected in [
        [true, true, true, false, false],
        // Nor does it tell what is denied.
        [false, false, false, false, false],
    ] {
        let run = chat.python(compare).await;
        let result = serde_json::from_str::<Value>(run["result_preview"].as_str().unwrap());
        assert_eq!(result.unwrap(), json!(expected), "{run}");
        chat.set_rule("deny").await;
    }
}

#[tokio::test]
async fn a_script_asks_before_the_ide_does_more_than_look() {
    let chat = Chat::new().await;
    let free = chat.command(LINT).await;
    assert_eq!(free["result_preview"], format!("\"did {LINT}\""), "{free}");
    chat.asks(RUN).await;
    chat.set_rule("ask").await;
    chat.asks(LINT).await;
    chat.set_rule("deny").await;
    let denied = chat.command(LINT).await;
    assert_eq!(denied["error"]["type"], "PermissionError", "{denied}");
    assert_eq!(denied["error"]["message"], "mode policy: deny");
    assert_eq!(*chat.ide.commands.lock().unwrap(), [LINT]);
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial(permission_decision_hooks)]
async fn a_hook_can_deny_a_command_that_only_looks() {
    use crate::ext::hooks_runner::clear_hook_cache_for_tests;
    let chat = Chat::new().await;
    let hooks = "hooks:\n  PreToolUse:\n    - matcher: mcp_ide_.*\n      hooks:\n        \
        - type: command\n          command: 'echo hook-denied >&2; exit 2'\n";
    std::fs::write(chat.app.gcx.config_dir.join("hooks.yaml"), hooks).unwrap();
    clear_hook_cache_for_tests();
    let denied = chat.command(LINT).await;
    clear_hook_cache_for_tests();
    assert_eq!(denied["error"]["type"], "PermissionError", "{denied}");
    let message = denied["error"]["message"].as_str().unwrap();
    assert!(message.contains("hook-denied"), "{message}");
    assert!(chat.ide.commands.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_command_list_of_the_chat_has_its_lent_skills() {
    let chat = Chat::new().await;
    let complete = |chat_id: Option<&str>| {
        let request = json!({"query": "/ide", "cursor": 4, "top_n": 5, "chat_id": chat_id});
        async {
            let answer = post_api(&chat.app, "/at-command-completion", request).await;
            answer["completions"].clone()
        }
    };
    assert_eq!(
        complete(Some(CHAT)).await,
        json!(["/ide:pycharm-code-analysis"])
    );
    assert_eq!(complete(None).await, json!([]));
    chat.release().await;
    assert_eq!(complete(Some(CHAT)).await, json!([]));
}

#[tokio::test]
async fn stop_reaches_the_ide_and_the_next_prompt_can_use_tools() {
    let chat = Chat::new().await;
    let prompt = |id: &str, command: &str| {
        let reply = tool_call(id, "python", script(command));
        chat.model.replies.lock().unwrap().push_back(reply);
        chat.send(json!({"type": "user_message", "content": "Check a.py"}))
    };
    prompt("c1", WAIT).await;
    soon("the call", chat.ide.waiting.notified()).await;
    chat.send(json!({"type": "abort"})).await;
    soon("the cancellation", chat.ide.cancelled.notified()).await;

    prompt("c2", LINT).await;
    soon("the end of the turn", chat.model.done.notified()).await;
    let news = chat.news();
    let result = format!("did {LINT}");
    assert!(news.last().unwrap().contains(&result), "{news:#?}");
    assert_eq!(*chat.ide.commands.lock().unwrap(), [WAIT, LINT]);
}

/// The values that are logged on this thread.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<String>>);

impl tracing::Subscriber for Log {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::INFO
    }

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(
            &mut |_: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                let line = format!("{value:?}\n");
                self.0.lock().unwrap().push_str(&line);
            },
        );
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn scripts_stay_out_of_the_log_while_tools_are_lent() {
    let log = Log::default();
    // With a single subscriber, a parallel test that is the first to log a line turns it off.
    let _second = tracing::Dispatch::new(Log::default());
    let _logging = tracing::subscriber::set_default(log.clone());
    let chat = Chat::new().await;
    std::fs::write(chat.dir.path().join("canary.py"), "").unwrap();
    let lint = script("lint_files --files canary.py");
    chat.turn([tool_call("c1", "python", lint)]).await;
    let run = script("run_notebook_cell --file_path canary.ipynb");
    let turn = chat.turn([tool_call("c2", "python", run)]);
    let ((), shown) = tokio::join!(turn, chat.reject());
    assert!(shown.unwrap().contains("canary"));
    let invalid = json!({"code": "1", "canary": 1});
    chat.turn([tool_call("c3", "python", invalid)]).await;
    let text = log.0.lock().unwrap().clone();
    assert!(text.contains("Executing tool: python"), "{text}");
    assert!(text.contains("Tool execution failed: python"), "{text}");
    assert!(!text.contains("canary"), "{text}");

    chat.release().await;
    chat.turn([tool_call("c4", "python", json!({"code": "'canary'"}))])
        .await;
    let text = log.0.lock().unwrap().clone();
    assert!(text.contains("canary"), "{text}");
}
