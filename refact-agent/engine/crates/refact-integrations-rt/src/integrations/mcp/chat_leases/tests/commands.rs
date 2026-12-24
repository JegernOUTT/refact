//! What an editor gives to the commands of a chat.

use super::*;
use crate::tools::tool_process::ToolProcessStart;
use crate::tools::tool_shell::ToolShell;

const ACCESS: &str = "canary-access";
const SOCKET: &str = "/run/canary-socket";
/// Names the editor's program, and tells whether the command has the editor's variables.
/// A process also shows its command, so that must not contain the words to look for.
const PROBE: &str = r#"command -v air-ide || printf 'no %s\n' program
[ "$AIR_CLI_SOCKET $AIR_CLI_ACCESS" = "/run/canary-socket canary-access" ] && printf 'signed %s\n' in"#;

impl Engine {
    /// A folder with the program `air-ide`.
    fn program(&self, folder: &str) -> PathBuf {
        let folder = self.dir.path().join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::os::unix::fs::symlink("/bin/sh", folder.join("air-ide")).unwrap();
        folder
    }

    /// A lease of nothing else.
    fn commands(&self, env: Value, path: &[PathBuf]) -> LeaseRequest {
        serde_json::from_value(json!({
            "request_id": Uuid::new_v4().to_string(),
            "ttl_ms": 45_000,
            "cwd": self.dir.path(),
            "command_env": env,
            "command_path": path,
            "servers": [],
        }))
        .unwrap()
    }

    /// What JetBrains Air gives to its agent.
    fn air(&self) -> LeaseRequest {
        let env = json!({"AIR_CLI_SOCKET": SOCKET, "AIR_CLI_ACCESS": ACCESS});
        self.commands(env, &[self.program("air")])
    }

    /// What a command prints that the model runs with this tool.
    async fn run(&self, ccx: &Arc<AMutex<AtCommandsContext>>, tool: &str, command: &str) -> String {
        let command = format!("{command}\nprintf 'the %s\\n' end");
        let mut args = HashMap::from([
            ("command".to_owned(), json!(command)),
            ("description".to_owned(), json!("Test")),
        ]);
        let config_path = String::new();
        let mut tool: Box<dyn Tool + Send> = match tool {
            "shell" => Box::new(ToolShell {
                cfg: Default::default(),
                config_path,
            }),
            _ => {
                args.insert("startup_wait_keyword".into(), json!("the end"));
                args.insert("startup_wait_ms".into(), json!(SOON.as_millis() as u64));
                Box::new(ToolProcessStart {
                    config_path,
                })
            }
        };
        let call = "call".to_owned();
        let running = tool.tool_execute(ccx.clone(), &call, &args);
        let (_, results) = soon("the command", running).await.unwrap();
        let [ContextEnum::ChatMessage(message)] = &results[..] else {
            panic!("a command answers with a message");
        };
        let text = message.content.content_text_only();
        assert!(text.contains("the end"), "{text}");
        text
    }
}

#[tokio::test]
async fn only_commands_of_the_chat_itself_get_them_and_only_during_the_lease() {
    let engine = Engine::new().await;
    let request = engine.air();
    let grant = engine.lend_request("chat", [0; 32], request).await.unwrap();
    assert_eq!(engine.catalog("chat").await.chat_mcp, None, "no tools");
    let chat = engine.context("chat").await;
    for tool in ["shell", "process_start"] {
        let text = engine.run(&chat, tool, PROBE).await;
        assert!(text.contains("/air/air-ide\n"), "{tool}: {text}");
        assert!(text.contains("signed in"), "{tool}: {text}");
    }

    type Change = fn(&mut AtCommandsContext);
    let strangers: [(&str, &str, Change); 4] = [
        ("another chat", "other", |_| {}),
        ("a child agent", "chat", |ccx| {
            ccx.background_agent_id = Some("agent".into())
        }),
        ("a restricted child", "chat", |ccx| {
            ccx.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::Only(vec![
                "shell".into(),
                "process_start".into(),
            ]))
        }),
        ("a subchat", "chat", |ccx| ccx.subchat_depth = 1),
    ];
    let has_nothing = |who: &str, text: String| {
        assert!(text.contains("no program"), "{who}: {text}");
        assert!(!text.contains("signed in"), "{who}: {text}");
    };
    for (who, id, change) in strangers {
        let ccx = engine.context(id).await;
        change(&mut *ccx.lock().await);
        for tool in ["shell", "process_start"] {
            has_nothing(who, engine.run(&ccx, tool, PROBE).await);
        }
    }

    let leases = engine.gcx().chat_leases();
    let released = leases.release("chat", &grant.lease_id, &grant.token).await;
    assert_eq!(released, Ok(true));
    for tool in ["shell", "process_start"] {
        has_nothing("after the release", engine.run(&chat, tool, PROBE).await);
    }
    let remembered = leases.state.lock().leases[0].clone();
    assert_eq!(*remembered.commands.lock(), ExecLentEnv::default());
}

#[tokio::test]
async fn the_newest_lease_comes_before_the_others_and_the_users_variables() {
    let engine = Engine::new().await;
    let own = "PATH: /own/bin:/usr/bin:/bin\nAIR_CLI_SOCKET: own\nOWN: own\n";
    std::fs::write(engine.gcx().config_dir.join("variables.yaml"), own).unwrap();
    let (older, newer) = (engine.program("older"), engine.program("newer"));
    let mut grants = Vec::new();
    for (env, path) in [
        (json!({"AIR_CLI_SOCKET": "older", "OLDER": "older"}), &older),
        (json!({"AIR_CLI_SOCKET": "newer"}), &newer),
    ] {
        // Air names the same folder in every session.
        let request = engine.commands(env, &[path.clone(), engine.dir.path().into()]);
        grants.push(engine.lend_request("chat", [0; 32], request).await.unwrap());
    }
    // A renewal does not make a lease a new one, and takes nothing away.
    let leases = engine.gcx().chat_leases();
    leases
        .renew("chat", &grants[0].lease_id, &grants[0].token, None)
        .unwrap();
    let ccx = engine.context("chat").await;
    let print = r#"echo "$PATH|$AIR_CLI_SOCKET|$OLDER|$OWN|""#;
    let text = engine.run(&ccx, "shell", print).await;
    let shared = engine.dir.path().display();
    let (older, newer) = (older.display(), newer.display());
    let expected = format!("{newer}:{shared}:{older}:/own/bin:/usr/bin:/bin|newer|older|own|\n");
    assert!(text.contains(&expected), "{text}\nis not\n{expected}");
}

#[tokio::test]
async fn what_no_command_can_have_is_left_out() {
    let (log, _second, _logging) = Log::start();
    let engine = Engine::new().await;
    let env = json!({
        "GOOD": "good", "PATH": "/canary", "A=B": "canary", "": "canary", "NUL": "canary\0",
    });
    let good = engine.program("good");
    let path = [
        "relative/canary".into(),
        "/canary:/bin".into(),
        "/canary\0".into(),
        good.clone(),
    ];
    let request = engine.commands(env, &path);
    engine.lend_request("chat", [0; 32], request).await.unwrap();
    let ccx = engine.context("chat").await;
    let print = r#"echo "$GOOD|$PATH|""#;
    let text = engine.run(&ccx, "shell", print).await;
    let own = std::env::var("PATH").unwrap();
    let expected = format!("good|{}:{own}|\n", good.display());
    assert!(text.contains(&expected), "{text}\nis not\n{expected}");
    let log = log.text();
    assert!(log.contains("left_out=7"), "{log}");
    assert!(!log.contains("canary"), "{log}");
}

#[tokio::test]
async fn nobody_sees_the_values() {
    let (log, _second, _logging) = Log::start();
    let engine = Engine::new().await;
    let request = engine.air();
    let grant = engine.lend_request("chat", [0; 32], request).await.unwrap();
    let mut thread = thread("chat");
    let command = "env; echo \"$AIR_CLI_ACCESS\" >&2; echo the end";
    let args = |tool: &str| {
        let mut args = json!({
            "command": command, "description": "Test", "needs_confirmation": true,
        });
        if tool == "process_start" {
            args["startup_wait_keyword"] = json!("the end");
            args["startup_wait_ms"] = json!(SOON.as_millis() as u64);
        }
        args
    };
    let mut seen = Vec::new();
    for tool in ["shell", "process_start"] {
        let asked = engine.asks(&thread, tool, args(tool)).await;
        seen.push(asked.expect("the model wanted an approval"));
    }
    thread.auto_approve_dangerous_commands = true;
    engine.open_chat(&thread).await;
    let calls = ["shell", "process_start"].map(|tool| {
        serde_json::from_value(json!({
            "id": tool, "index": 0, "type": "function",
            "function": {"name": tool, "arguments": args(tool).to_string()},
        }))
        .unwrap()
    });
    let (results, _) = crate::chat::tools::execute_tools(
        engine.app.clone(),
        &calls,
        &[],
        &thread,
        "agent",
        Some("model"),
        crate::chat::tools::ExecuteToolsOptions {
            catalog: Some(engine.catalog("chat").await),
            ..Default::default()
        },
    )
    .await;
    // What the model reads and the chat keeps.
    for result in &results {
        let text = result.content.content_text_only();
        assert!(text.contains("AIR_CLI_ACCESS=***"), "{text}");
        assert!(text.contains("AIR_CLI_SOCKET=***"), "{text}");
        seen.push(serde_json::to_string(result).unwrap());
    }
    assert_eq!(results.len(), 2);
    let registry = &engine.app.runtime.exec_registry;
    let processes = registry.list(Default::default()).await;
    assert_eq!(processes.len(), 2);
    for process in &processes {
        let id = &process.meta.process_id;
        seen.push(serde_json::to_string(process).unwrap());
        seen.push(format!("{process:?}"));
        seen.push(format!("{:?}", registry.read_complete(id, 0, None).await));
        seen.push(format!("{:?}", registry.read_raw_capture(id).await));
    }
    let leases = engine.gcx().chat_leases();
    let released = leases.release("chat", &grant.lease_id, &grant.token).await;
    assert_eq!(released, Ok(true));
    seen.push(log.text());
    for text in seen {
        assert!(!text.contains("canary"), "{text}");
    }
}
