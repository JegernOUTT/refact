use std::sync::{Arc, Mutex};

use super::super::bounded::{run, run_paused};
use super::*;
use crate::backend::Method;
use crate::testing::{reply, FakeBackend, PROJECT};

const LEASES: &str = "/chats/*/mcp-leases";
const RENEW: &str = "/chats/*/mcp-leases/*/renew";
const RELEASE: &str = "/chats/*/mcp-leases/*/release";

type Answer = Result<EngineReply, BackendError>;

thread_local! {
    pub(super) static GIVEN_BY_AIR: std::cell::RefCell<AirCli> = Default::default();
}

impl AirCli {
    /// The sessions of this test find it in the environment.
    pub(crate) fn give() {
        GIVEN_BY_AIR.set(Self {
            vars: BTreeMap::from([("AIR_CLI_ACCESS".into(), "air-secret".into())]),
            directory: Some("/air/bin".into()),
        });
    }
}

fn http(name: &str) -> McpServer {
    McpServer::Http {
        name: name.into(),
        url: "http://127.0.0.1:1/mcp?key=url-secret".into(),
        headers: vec![("Authorization".into(), "Bearer header-secret".into())],
    }
}

fn stdio(name: &str, command: &str, env: &[(&str, &str)]) -> McpServer {
    McpServer::Stdio {
        name: name.into(),
        command: command.into(),
        args: vec!["--token=arg-secret".into()],
        env: env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    }
}

fn granted(number: usize) -> Answer {
    reply(
        201,
        json!({
            "lease_id": format!("lease-{number}"), "token": format!("token-{number}"), "expires_in_ms": 45000,
            "servers": [{"name": "docs", "status": "connected", "tool_count": 31}],
        }),
    )
}

fn answer(backend: &FakeBackend, pattern: &str, answers: Vec<Answer>) {
    let answers = Mutex::new(answers.into_iter());
    backend.route(Method::Post, pattern, move |call| {
        let next = answers.lock().unwrap().next();
        next.unwrap_or_else(|| panic!("an unexpected call to {}", call.path))
    });
}

fn lost() -> Answer {
    Err(BackendError::OutcomeUnknown("the reply was lost".into()))
}

/// An engine that grants "lease-1", "lease-2" and so on.
fn engine() -> Arc<FakeBackend> {
    let backend = FakeBackend::new("/work/demo");
    answer(&backend, LEASES, (1..10).map(granted).collect());
    backend.route(Method::Post, RENEW, |_| {
        reply(200, json!({"expires_in_ms": 45000}))
    });
    backend.route(Method::Post, RELEASE, |_| {
        reply(200, json!({"revoked": true, "cleanup": "complete"}))
    });
    backend
}

async fn attach(
    backend: &Arc<FakeBackend>,
    servers: Vec<McpServer>,
) -> Result<(McpLease, Vec<McpStatus>), BackendError> {
    attach_with(backend, servers, &[]).await
}

async fn attach_with(
    backend: &Arc<FakeBackend>,
    servers: Vec<McpServer>,
    skill_roots: &[&str],
) -> Result<(McpLease, Vec<McpStatus>), BackendError> {
    let air_cli = AirCli::of_this_process();
    let engine = Engine::new(backend.clone(), PROJECT);
    let roots = skill_roots.iter().map(PathBuf::from).collect();
    McpLease::attach(
        engine,
        "chat",
        Path::new("/work/demo"),
        "Zed",
        servers,
        roots,
        air_cli,
    )
    .await
}

/// Lets virtual time pass, with everything that becomes due in it.
async fn pass(time: Duration) {
    sleep(time + Duration::from_millis(1)).await;
}

fn paths(backend: &FakeBackend, pattern: &str) -> Vec<String> {
    let calls = backend.calls_to(Method::Post, pattern);
    calls.into_iter().map(|call| call.path).collect()
}

/// A directory of its own, removed at the end of the test.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("refact-acp-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, executable: bool) -> PathBuf {
        let file = self.0.join(name);
        std::fs::write(&file, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let _ = executable;
        file
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn environment(directories: &[&Directory], endings: &[&str]) -> Environment {
    let path = std::env::join_paths(directories.iter().map(|directory| &directory.0)).unwrap();
    Environment {
        path: Some(path.into_string().unwrap()),
        endings: endings.iter().map(|ending| (*ending).to_owned()).collect(),
    }
}

#[test]
fn every_server_gets_a_status_and_one_failure_spares_the_others() {
    run_paused(async {
        let backend = engine();
        answer(
            &backend,
            LEASES,
            vec![reply(
                201,
                json!({
                    "lease_id": "lease-1", "token": "token-1", "expires_in_ms": 45000,
                    "servers": [
                        {"name": "docs", "status": "connected", "tool_count": 31},
                        {"name": "slow", "status": "failed", "code": "connect_timeout",
                         "message": "no answer from http://127.0.0.1:1/mcp?key=url-secret with header-secret"},
                        {"name": "silent", "status": "failed", "code": "connect_timeout"},
                    ],
                }),
            )],
        );
        let servers = vec![
            stdio("missing", "refact-acp-no-such-command", &[]),
            http("docs"),
            http("slow"),
            http("silent"),
            http("forgotten"),
        ];
        let debug = format!("{servers:?}");
        let (lease, statuses) = attach(&backend, servers).await.unwrap();
        let status = |name: &str, result: Result<usize, &str>| McpStatus {
            name: name.into(),
            result: result.map_err(str::to_owned),
        };
        assert_eq!(
            statuses,
            [
                status(
                    "missing",
                    Err("the command refact-acp-no-such-command was not found")
                ),
                status("docs", Ok(31)),
                status("slow", Err("no answer from … with …")),
                status("silent", Err("connect_timeout")),
                status("forgotten", Err("Refact did not report on it")),
            ]
        );

        let request = backend.calls_to(Method::Post, LEASES)[0]
            .body
            .clone()
            .unwrap();
        assert_eq!(request["client"], "Zed");
        assert_eq!(request["ttl_ms"], 45000);
        assert_eq!(request["cwd"], "/work/demo");
        assert_eq!(request["servers"].as_array().unwrap().len(), 4);
        assert_eq!(
            request["servers"][0],
            json!({
                "type": "http", "name": "docs", "url": "http://127.0.0.1:1/mcp?key=url-secret",
                "headers": [{"name": "Authorization", "value": "Bearer header-secret"}],
            })
        );
        let shown = format!("{debug} {lease:?} {statuses:?}");
        for secret in ["url-secret", "header-secret", "arg-secret", "token-1"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    });
}

#[test]
fn a_lease_can_consist_of_what_air_gives_to_commands() {
    run(async {
        let backend = engine();
        AirCli::give();
        let (lease, _) = attach(&backend, Vec::new()).await.unwrap();
        GIVEN_BY_AIR.take();
        let (_second, _) = attach(&backend, vec![http("docs")]).await.unwrap();
        let requests = backend.calls_to(Method::Post, LEASES);
        let [with, without] = [0, 1].map(|index| requests[index].body.clone().unwrap());
        assert_eq!(with["servers"], json!([]));
        assert_eq!(with["command_env"], json!({"AIR_CLI_ACCESS": "air-secret"}));
        assert_eq!(with["command_path"], json!(["/air/bin"]));
        for field in ["command_env", "command_path"] {
            assert!(without.get(field).is_none(), "{without}");
        }
        assert!(!format!("{lease:?}").contains("air-secret"));
    });
}

#[test]
fn only_what_belongs_to_airs_program_is_taken_from_the_environment() {
    let (users, airs, other) = (Directory::new(), Directory::new(), Directory::new());
    users.file("air-ide", false);
    airs.file("air-ide", true);
    other.file("air-ide", true);
    let path = environment(&[&users, &airs, &other], &[]);
    let vars = |names: &[&str]| -> Vec<(OsString, OsString)> {
        let vars = names.iter().map(|name| (name.into(), "value".into()));
        vars.collect()
    };
    let all = vars(&[
        "AIR_CLI_SOCKET",
        "HOME",
        "AIR_CLI_ACCESS",
        "AIR_CLIENT",
        "MY_AIR_CLI_X",
    ]);
    let found = AirCli::among(all.into_iter(), &path);
    let names: Vec<_> = found.vars.keys().map(String::as_str).collect();
    assert_eq!(names, ["AIR_CLI_ACCESS", "AIR_CLI_SOCKET"]);
    assert_eq!(found.directory.as_ref(), Some(&airs.0));

    // Without a variable, the program is the user's own, and its folder stays where it is.
    let nothing = AirCli::among(vars(&["HOME"]).into_iter(), &path);
    assert!(nothing == AirCli::default());
    let windows = Directory::new();
    windows.file("air-ide.exe", true);
    for (path, directory) in [
        (
            environment(&[&windows], &[".com", ".exe"]),
            Some(&windows.0),
        ),
        (environment(&[&users], &[]), None),
    ] {
        let found = AirCli::among(vars(&["AIR_CLI_ACCESS"]).into_iter(), &path);
        assert!(!found.is_empty());
        assert_eq!(found.directory.as_ref(), directory);
    }
}

#[test]
fn without_a_server_that_can_start_the_engine_is_not_asked() {
    run(async {
        let backend = engine();
        let (lease, statuses) = attach(&backend, Vec::new()).await.unwrap();
        assert!(statuses.is_empty());
        lease.release().await;
        let missing = vec![stdio("missing", "refact-acp-no-such-command", &[])];
        let (_lease, statuses) = attach(&backend, missing).await.unwrap();
        assert_eq!(statuses.len(), 1);
        assert!(backend.calls().is_empty());
    });
}

#[test]
fn the_lease_is_renewed_and_replaced_after_the_engine_lost_it() {
    run_paused(async {
        for lost_with in [404, 410] {
            let backend = engine();
            let (lease, _) = attach(&backend, vec![http("docs")]).await.unwrap();
            pass(RENEW_EVERY).await;
            let renewal = backend.calls_to(Method::Post, RENEW)[0].clone();
            assert_eq!(renewal.path, "/chats/chat/mcp-leases/lease-1/renew");
            assert_eq!(
                renewal.body,
                Some(json!({"token": "token-1", "skill_roots": []}))
            );
            assert_eq!(paths(&backend, LEASES).len(), 1);

            // A failure to reach the engine does not mean that the lease is gone.
            answer(
                &backend,
                RENEW,
                vec![
                    Err(BackendError::NotSent("restarting".into())),
                    reply(502, Value::Null),
                    reply(lost_with, json!({"code": "lease_unknown"})),
                    reply(200, json!({"expires_in_ms": 45000})),
                ],
            );
            pass(RENEW_EVERY * 2).await;
            assert_eq!(paths(&backend, LEASES).len(), 1);
            pass(RENEW_EVERY).await;
            let leases = backend.calls_to(Method::Post, LEASES);
            let [first, second] = &leases[..] else {
                panic!("{leases:?}");
            };
            let (first, second) = (first.body.as_ref().unwrap(), second.body.as_ref().unwrap());
            assert_ne!(first["request_id"], second["request_id"]);
            assert_eq!(first["servers"], second["servers"]);
            pass(RENEW_EVERY).await;
            let renewed = paths(&backend, RENEW).pop().unwrap();
            assert_eq!(renewed, "/chats/chat/mcp-leases/lease-2/renew");

            lease.release().await;
            let release = &backend.calls_to(Method::Post, RELEASE)[..];
            assert_eq!(release.len(), 1);
            assert_eq!(release[0].path, "/chats/chat/mcp-leases/lease-2/release");
            assert_eq!(release[0].body, Some(json!({"token": "token-2"})));
            let calls = backend.calls().len();
            pass(RENEW_EVERY * 4).await;
            assert_eq!(backend.calls().len(), calls);
        }
    });
}

#[test]
fn a_lease_that_cannot_be_replaced_yet_is_asked_for_again() {
    run_paused(async {
        let backend = engine();
        let (lease, _) = attach(&backend, vec![http("docs")]).await.unwrap();
        answer(&backend, RENEW, vec![reply(404, Value::Null)]);
        answer(&backend, LEASES, vec![reply(503, Value::Null), granted(5)]);
        pass(RENEW_EVERY * 2).await;
        assert_eq!(paths(&backend, LEASES).len(), 3);
        lease.release().await;
        assert_eq!(
            paths(&backend, RELEASE),
            ["/chats/chat/mcp-leases/lease-5/release"]
        );
    });
}

#[test]
fn folders_with_skills_can_be_exchanged() {
    run_paused(async {
        let backend = engine();
        let folders = ["/skills/a", "relative", "/skills/a"];
        let (lease, statuses) = attach_with(&backend, Vec::new(), &folders).await.unwrap();
        assert!(statuses.is_empty());
        let body = |pattern: &str, index: usize| {
            let calls = backend.calls_to(Method::Post, pattern);
            calls.into_iter().nth(index).unwrap().body.unwrap()
        };
        assert_eq!(body(LEASES, 0)["servers"], json!([]));
        assert_eq!(body(LEASES, 0)["skill_roots"], json!(["/skills/a"]));

        // At once, and again with every renewal.
        let set = |roots: &[&str]| lease.set_skill_roots(roots.iter().map(PathBuf::from).collect());
        assert_eq!(set(&["/skills/b"]).await, Ok(()));
        assert_eq!(paths(&backend, RENEW).len(), 1);
        assert_eq!(body(RENEW, 0)["skill_roots"], json!(["/skills/b"]));
        pass(RENEW_EVERY).await;
        assert_eq!(body(RENEW, 1)["skill_roots"], json!(["/skills/b"]));

        // What did not get through is made up for.
        let renewed = || reply(200, json!({"expires_in_ms": 45000}));
        answer(
            &backend,
            RENEW,
            vec![lost(), renewed(), reply(404, Value::Null), renewed()],
        );
        assert_eq!(set(&["/skills/c"]).await, Err(lost().unwrap_err()));
        pass(RENEW_EVERY).await;
        assert_eq!(body(RENEW, 3)["skill_roots"], json!(["/skills/c"]));
        assert_eq!(set(&[]).await, Ok(()), "with another lease");
        assert_eq!(body(LEASES, 1)["skill_roots"], json!([]));
        assert_eq!(paths(&backend, LEASES).len(), 2);

        let many: Vec<_> = (0..40).map(|n| format!("/skills/{n}")).collect();
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        assert_eq!(set(&many).await, Ok(()));
        let sent = body(RENEW, 5)["skill_roots"].as_array().unwrap().len();
        assert_eq!(sent, 16, "the engine refuses more");

        let late = set(&["/skills/d"]);
        lease.release().await;
        drop(late);
        let (nothing, _) = attach(&backend, Vec::new()).await.unwrap();
        assert!(nothing.set_skill_roots(Vec::new()).await.is_err());
    });
}

#[test]
fn a_dropped_lease_is_released() {
    run_paused(async {
        let backend = engine();
        let (lease, _) = attach(&backend, vec![http("docs")]).await.unwrap();
        drop(lease);
        backend.wait_for_call(Method::Post, RELEASE, 0).await;
        pass(RENEW_EVERY * 4).await;
        assert!(paths(&backend, RENEW).is_empty());
        assert_eq!(paths(&backend, RELEASE).len(), 1);
    });
}

#[test]
fn a_lost_reply_to_a_creation_is_repeated_with_the_same_request() {
    run_paused(async {
        let backend = engine();
        answer(&backend, LEASES, vec![lost(), granted(1)]);
        let (_lease, statuses) = attach(&backend, vec![http("docs")]).await.unwrap();
        assert_eq!(statuses[0].result, Ok(31));
        let creations = backend.calls_to(Method::Post, LEASES);
        assert_eq!(creations.len(), 2);
        assert_eq!(creations[0], creations[1]);

        let backend = engine();
        answer(&backend, LEASES, vec![lost(), lost(), lost()]);
        let error = attach(&backend, vec![http("docs")]).await.unwrap_err();
        assert_eq!(error, lost().unwrap_err());
    });
}

#[test]
fn a_lease_granted_to_a_caller_who_gave_up_is_released() {
    run_paused(async {
        let backend = engine();
        answer(&backend, LEASES, vec![lost(), granted(1)]);
        let attaching =
            tokio::time::timeout(CREATE_AGAIN_AFTER / 2, attach(&backend, vec![http("docs")]));
        assert!(attaching.await.is_err());
        backend.wait_for_call(Method::Post, RELEASE, 0).await;
        assert_eq!(paths(&backend, LEASES).len(), 2);
    });
}

#[test]
fn a_refusal_does_not_quote_the_request() {
    run(async {
        let backend = engine();
        answer(
            &backend,
            LEASES,
            vec![reply(
                400,
                json!({"error": "bad header value Bearer header-secret"}),
            )],
        );
        let error = attach(&backend, vec![http("docs")]).await.unwrap_err();
        assert_eq!(
            error,
            BackendError::Unavailable("Refact refused it (status 400)".into())
        );
    });
}

#[test]
fn a_bare_command_is_found_on_the_path_of_this_process() {
    let (first, second) = (Directory::new(), Directory::new());
    first.file("tool", false);
    let tool = second.file("tool", true);
    let local = first.file("local", true);
    let environment = environment(&[&first, &second], &[]);
    let find = |command: &str| environment.find(Path::new(command), &first.0);
    if cfg!(unix) {
        assert_eq!(find("tool"), Some(tool.clone()));
    }
    assert_eq!(find("./local"), Some(first.0.join("./local")));
    assert_eq!(find(local.to_str().unwrap()), Some(local));
    assert_eq!(find("./absent"), None);
    assert_eq!(find("absent"), None);
}

#[test]
fn windows_endings_complete_a_command() {
    let directory = Directory::new();
    directory.file("npx", true);
    let script = directory.file("npx.CMD", true);
    let program = directory.file("server.exe", true);
    let environment = environment(&[&directory], &[".EXE", ".CMD"]);
    let find = |command: &str| environment.find(Path::new(command), Path::new("/"));
    assert_eq!(find("npx"), Some(script));
    assert_eq!(find("server.exe"), Some(program));
    assert_eq!(find("server.txt"), None);
}

#[test]
fn the_path_goes_along_unless_the_client_set_one() {
    let directory = Directory::new();
    let tool = directory.file("tool", true);
    let environment = environment(&[&directory], &[]);
    let path = environment.path.clone().unwrap();
    let describe = |env: &[(&str, &str)]| {
        environment
            .describe(&stdio("idea", "tool", env), Path::new("/"))
            .unwrap()
    };
    assert_eq!(
        describe(&[("KEY", "value")]),
        json!({
            "type": "stdio", "name": "idea", "command": tool, "args": ["--token=arg-secret"],
            "env": [{"name": "KEY", "value": "value"}, {"name": "PATH", "value": path}],
        })
    );
    assert_eq!(
        describe(&[("PATH", "/own")])["env"],
        json!([{"name": "PATH", "value": "/own"}])
    );
}
