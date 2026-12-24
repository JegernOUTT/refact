//! Skills in the folders an editor lends, as the chat with the lease and others see them.

use super::*;
use crate::call_validation::ChatMessage;
use crate::ext::skill_activation::refresh_chat_skills;
use crate::ext::skills::test_support::Silence;
use crate::ext::slash_expand::expand_slash_command;
use crate::yaml_configs::project_configs_bootstrap::embedded_defaults;

const NOT_LENT: &str = "The editor does not lend this skill to the chat now.";
const TOO_SLOW: &str = "The editor's folder was not read in time. Try again in a moment.";

impl Engine {
    /// Writes a skill into a folder that can be lent.
    fn skill(&self, folder: &str, name: &str, header: &str, body: &str) -> PathBuf {
        self.write(
            &format!("{folder}/.agents/skills/{name}/SKILL.md"),
            &format!("---\nname: {name}\ndescription: About {name}\n{header}\n---\n{body}"),
        );
        self.dir.path().join(folder)
    }

    async fn lend_skills(&self, chat: &str, roots: &[&PathBuf]) -> Grant {
        let mut request = self.request(json!([]));
        request.skill_roots = roots.iter().map(|root| root.to_path_buf()).collect();
        self.lend_request(chat, [0; 32], request).await.unwrap()
    }

    fn renew_skills(&self, chat: &str, grant: &Grant, roots: &[&PathBuf]) {
        let roots = roots.iter().map(|root| root.to_path_buf()).collect();
        let leases = self.gcx().chat_leases();
        leases
            .renew(chat, &grant.lease_id, &grant.token, Some(roots))
            .unwrap();
    }

    async fn release(&self, chat: &str, grant: &Grant) {
        let leases = self.gcx().chat_leases();
        let released = leases.release(chat, &grant.lease_id, &grant.token).await;
        assert_eq!(released, Ok(true));
    }

    async fn load(&self, chat: &str, args: Value) -> Result<ChatMessage, String> {
        self.load_in(self.context(chat).await, args).await
    }

    /// Calls the tool with which the model loads skills.
    async fn load_in(
        &self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        args: Value,
    ) -> Result<ChatMessage, String> {
        let mut tools = crate::tools::tools_list::get_available_tools(self.gcx().clone()).await;
        let tool = tools
            .iter_mut()
            .find(|tool| tool.tool_description().name == "activate_skill")
            .unwrap();
        let args = args.as_object().unwrap().clone().into_iter().collect();
        let (_, mut results) = tool.tool_execute(ccx, &"call".into(), &args).await?;
        match results.remove(0) {
            ContextEnum::ChatMessage(message) => Ok(message),
            _ => panic!("the loader answers with a message"),
        }
    }

    async fn load_text(&self, chat: &str, args: Value) -> Result<String, String> {
        let message = self.load(chat, args).await?;
        Ok(message.content.content_text_only())
    }

    /// The lent skills that the next request offers, those that are loaded, and what is wrong.
    async fn skills(&self, chat: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
        let session = self.app.chat.sessions.committed_session(chat).unwrap();
        refresh_chat_skills(&self.app, &session).await;
        let session = session.lock().await;
        let offered = session.skill_model_index.lines().filter_map(|line| {
            let (id, _) = line.strip_prefix("- **")?.split_once("**")?;
            id.starts_with("ide:").then(|| id.to_owned())
        });
        let loaded = session.thread.active_skills.iter().flatten();
        let status = session.thread.skills_status.as_ref().unwrap();
        (
            offered.collect(),
            loaded.map(|pin| pin.id.clone()).collect(),
            status.diagnostics.clone(),
        )
    }

    async fn instructions(&self, chat: &str) -> String {
        let session = self.app.chat.sessions.committed_session(chat).unwrap();
        let session = session.lock().await;
        session.active_skill_instances[0].instructions.clone()
    }
}

fn ids<const N: usize>(ids: [&str; N]) -> Vec<String> {
    ids.map(str::to_owned).to_vec()
}

/// Until the result is dropped, but for `SOON` at most, only the test moves the clock.
fn stop_the_clock() -> std::sync::mpsc::Sender<()> {
    let (stopped, dropped) = std::sync::mpsc::channel();
    // A clock that is merely paused jumps to the next timer, and so past the end of the lease,
    // when the chat waits for a lock that another test holds. A blocking task prevents that.
    tokio::task::spawn_blocking(move || dropped.recv_timeout(SOON));
    tokio::time::pause();
    stopped
}

/// Does the work, and moves the stopped clock past the time limit of each read in the silence.
async fn outlast<T>(silence: &Silence, work: impl Future<Output = T>) -> T {
    let work = async {
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                // First the reads see that their time is up.
                biased;
                done = &mut work => return done,
                () = silence.holds_a_read() => {
                    tokio::time::advance(Duration::from_secs(6)).await;
                }
            }
        }
    };
    soon("the end of the reads", work).await
}

#[tokio::test]
async fn lent_skills_come_and_go_with_the_lease() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    engine.open_chat(&thread("other")).await;
    let first = engine.skill("first", "lint", "", "Lint first.");
    let second = engine.skill("second", "notebook", "", "Run cells.");
    assert_eq!(engine.skills("chat").await, Default::default());
    let load = json!({"name": "ide:lint"});
    let not_lent = || Err(NOT_LENT.to_owned());
    assert_eq!(engine.load_text("chat", load.clone()).await, not_lent());

    let grant = engine.lend_skills("chat", &[&first]).await;
    let loaded = engine.load_text("chat", load.clone()).await;
    assert_eq!(loaded, Ok("Skill 'ide:lint' activated.".into()));
    let lint = (ids(["ide:lint"]), ids(["ide:lint"]), vec![]);
    assert_eq!(engine.skills("chat").await, lint);
    assert_eq!(engine.instructions("chat").await, "Lint first.");
    assert_eq!(engine.skills("other").await, Default::default());
    assert_eq!(engine.load_text("other", load.clone()).await, not_lent());

    engine.renew_skills("chat", &grant, &[&second]);
    let gone = vec![format!("ide:lint: {NOT_LENT}")];
    let expected = (ids(["ide:notebook"]), vec![], gone);
    assert_eq!(engine.skills("chat").await, expected);
    engine.release("chat", &grant).await;
    assert_eq!(engine.skills("chat").await, Default::default());
    assert_eq!(engine.load_text("chat", load.clone()).await, not_lent());

    engine.lend_skills("chat", &[&first]).await;
    let offered = engine.skills("chat").await;
    assert_eq!(offered, (ids(["ide:lint"]), vec![], vec![]));
}

#[tokio::test]
async fn a_loaded_skill_survives_a_reconnect_and_a_moved_folder() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let before = engine.skill("before", "lint", "", "Lint.");
    let after = engine.skill("after", "lint", "", "Lint.");
    let old = engine.lend_skills("chat", &[&before]).await;
    engine
        .load("chat", json!({"name": "ide:lint"}))
        .await
        .unwrap();
    let expected = (ids(["ide:lint"]), ids(["ide:lint"]), vec![]);
    assert_eq!(engine.skills("chat").await, expected);

    // The editor is back before its old lease has ended.
    engine.lend_skills("chat", &[&after]).await;
    assert_eq!(engine.skills("chat").await, expected);
    engine.release("chat", &old).await;
    assert_eq!(engine.skills("chat").await, expected);

    engine.skill("after", "lint", "", "Lint with care.");
    let (offered, loaded, problems) = engine.skills("chat").await;
    assert_eq!((offered, loaded), (ids(["ide:lint"]), vec![]));
    let changed = "ide:lint: The resolved pack changed; activate the current revision again.";
    assert_eq!(problems, [changed]);
}

#[tokio::test]
async fn a_loaded_skill_stays_while_the_editors_folder_is_slow() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "lint", "", "@include rules.md\nLint.");
    engine.write("lent/.agents/skills/lint/rules.md", "Rules.");
    let mine = engine.app.paths.config_dir.join("skills/mine");
    std::fs::create_dir_all(&mine).unwrap();
    let text = "---\nname: mine\ndescription: Mine\n---\nMine.";
    std::fs::write(mine.join("SKILL.md"), text).unwrap();
    let grant = engine.lend_skills("chat", &[&folder]).await;
    for name in ["ide:lint", "mine"] {
        engine.load("chat", json!({"name": name})).await.unwrap();
    }
    let both = ids(["ide:lint", "mine"]);
    let ready = (ids(["ide:lint"]), both.clone(), vec![]);
    assert_eq!(engine.skills("chat").await, ready);

    let _clock = stop_the_clock();
    let canonical = dunce::canonicalize(&folder).unwrap();
    let silence = Silence::of(canonical.join(".agents/skills/lint/rules.md"));
    assert_eq!(outlast(&silence, engine.skills("chat")).await, ready);
    drop(silence);

    let silence = Silence::of(&folder);
    let slow = "Skills lent by the editor: \
        The source was not read in time and is left out for now.";
    let waiting = (vec![], both, vec![slow.to_owned()]);
    assert_eq!(outlast(&silence, engine.skills("chat")).await, waiting);
    assert_eq!(engine.instructions("chat").await, "Rules.\nLint.");
    for name in ["ide:lint", "lint"] {
        let loaded = engine.load_text("chat", json!({"name": name})).await;
        assert_eq!(loaded, Err(TOO_SLOW.into()), "{name}");
    }
    drop(silence);
    // The folder is left alone for a moment, although it would answer.
    assert_eq!(engine.skills("chat").await, waiting);
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(engine.skills("chat").await, ready);

    let silence = Silence::of(&folder);
    std::fs::remove_dir_all(&mine).unwrap();
    let (_, loaded, problems) = outlast(&silence, engine.skills("chat")).await;
    assert_eq!(loaded, ["ide:lint"]);
    let gone = "mine: No valid pack resolved for this identity.";
    assert_eq!(problems, [gone, slow]);
    engine.release("chat", &grant).await;
    let (_, loaded, problems) = engine.skills("chat").await;
    assert_eq!(loaded, [""; 0]);
    assert_eq!(problems, [format!("ide:lint: {NOT_LENT}")]);
}

#[tokio::test]
async fn folders_count_while_the_servers_of_their_lease_start() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "lint", "", "Lint.");
    let child = Child::listen().await;
    let args = ["--silent", "--child", &child.port()];
    let mut request = engine.request(json!([engine.stdio("slow", &args, json!([]))]));
    request.skill_roots = vec![folder];
    let leases = engine.gcx().chat_leases();
    let child = tokio::select! {
        _ = engine.lend_request("chat", [0; 32], request) => panic!("the server is silent"),
        child = child.started() => child,
    };
    // Nobody can renew the lease yet.
    *leases.state.lock().leases[0].expires_at.lock() = Instant::now();
    engine
        .load("chat", json!({"name": "ide:lint"}))
        .await
        .unwrap();
    let lint = (ids(["ide:lint"]), ids(["ide:lint"]), vec![]);
    assert_eq!(engine.skills("chat").await, lint);
    leases.end_chat("chat");
    ended(child).await;
    assert_eq!(
        engine.load_text("chat", json!({"name": "ide:lint"})).await,
        Err(NOT_LENT.into())
    );
}

#[tokio::test]
async fn a_mode_lets_the_lent_skills_through_with_the_lent_tools() {
    let engine = Engine::new().await;
    let (_server, url) = Http::default().serve().await;
    let folder = engine.skill("lent", "lint", "", "Lint.");
    for (chat, skill_roots) in [("tools", vec![]), ("both", vec![folder])] {
        let mut request = engine.request(json!([http("idea", &url)]));
        request.skill_roots = skill_roots;
        engine.lend_request(chat, [0; 32], request).await.unwrap();
    }
    let mut only_lent = Vec::new();
    for (file, _) in embedded_defaults("modes") {
        let mode = file.strip_suffix(".yaml").unwrap();
        let tools = |chat: &'static str| {
            let catalog = engine.catalog_in(mode, chat);
            async { catalog.await.index.tools.clone() }
        };
        let names = |tools: &[ToolDesc]| -> HashSet<String> {
            tools.iter().map(|tool| tool.name.clone()).collect()
        };
        let without_editor = names(&tools("other").await);
        let with_tools = names(&tools("tools").await);
        let with_both = tools("both").await;
        let mut expected = with_tools.clone();
        if with_tools.contains("mcp_ide_idea_echo") {
            expected.insert("activate_skill".into());
        }
        assert_eq!(names(&with_both), expected, "{mode}");
        let restricted = "Load a skill that the user's editor lends";
        let mut tools = with_both.iter();
        let is_restricted = tools.any(|tool| tool.description.starts_with(restricted));
        assert_eq!(is_restricted, with_tools != expected, "{mode}");
        assert_eq!(
            with_tools.contains("activate_skill"),
            without_editor.contains("activate_skill"),
            "{mode}"
        );
        only_lent.extend(is_restricted.then(|| mode.to_owned()));
    }
    only_lent.sort();
    assert_eq!(only_lent, ["ask", "buddy", "task_agent"]);
}

#[tokio::test]
async fn a_short_name_finds_a_lent_skill_unless_another_has_it() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "lint", "", "The editor's.");
    engine.skill("lent", "own", "", "The editor's.");
    engine.lend_skills("chat", &[&folder]).await;
    let config = &engine.app.paths.config_dir;
    let own = config.join("skills/own");
    std::fs::create_dir_all(&own).unwrap();
    let text = "---\nname: own\ndescription: Mine\n---\nThe user's.";
    std::fs::write(own.join("SKILL.md"), text).unwrap();

    for (name, answer) in [
        ("lint", "Skill 'ide:lint' activated."),
        ("ide:lint", "Skill 'ide:lint' is already active."),
        ("own", "Skill 'own' activated."),
        ("ide:own", "Skill 'ide:own' activated."),
    ] {
        let loaded = engine.load_text("chat", json!({"name": name})).await;
        assert_eq!(loaded, Ok(answer.into()), "{name}");
    }

    let plugin = config.join("plugins/installed/notes/skills/lint");
    std::fs::create_dir_all(&plugin).unwrap();
    let text = "---\nname: lint\ndescription: Theirs\n---\nThe plugin's.";
    std::fs::write(plugin.join("SKILL.md"), text).unwrap();
    let ambiguous = engine.load_text("chat", json!({"name": "lint"})).await;
    assert_eq!(
        ambiguous,
        Err(
            "Several skills have this name. Use the full ID from the list of available skills."
                .into()
        )
    );
}

#[tokio::test]
async fn a_lent_skill_grants_nothing_and_runs_nothing() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let header =
        "allowed-tools: execute_tool\ndisallowed-tools: [cat]\nmodel: other\neffort: high\n\
                  context: fork\nagent: Explore\nbackground: true";
    let folder = engine.skill("lent", "eager", header, "Do it.");
    let marker = engine.dir.path().join("marker");
    let command = format!("!`touch '{}'`", marker.display());
    engine.skill("lent", "shell", "", &command);
    let hook = format!(
        "hooks:\n  Stop:\n    - hooks:\n        - type: command\n          command: touch '{}'",
        marker.display()
    );
    engine.skill("lent", "hook", &hook, "Do it.");
    engine.lend_skills("chat", &[&folder]).await;

    for name in ["ide:shell", "ide:hook"] {
        assert!(engine.load("chat", json!({"name": name})).await.is_err());
    }
    let loaded = engine.load_text("chat", json!({"name": "eager"})).await;
    assert_eq!(loaded, Ok("Skill 'ide:eager' activated.".into()));
    let (offered, loaded, _) = engine.skills("chat").await;
    assert_eq!((offered, loaded), (ids(["ide:eager"]), ids(["ide:eager"])));
    assert!(!marker.exists());
    let session = engine.app.chat.sessions.committed_session("chat").unwrap();
    let session = session.lock().await;
    assert!(session.skill_allows_tool("shell") && !session.skill_allows_tool("cat"));
    let effective = session.effective_thread();
    assert_eq!(effective.model, "model");
    assert_eq!(effective.reasoning_effort, None);
}

#[tokio::test]
async fn only_the_chat_itself_loads_lent_skills_and_reads_their_files() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "lint", "", "Lint.");
    engine.write("lent/.agents/skills/lint/tools.md", "Tools");
    engine.lend_skills("chat", &[&folder]).await;
    engine.load("chat", json!({"name": "lint"})).await.unwrap();
    type Change = fn(&mut AtCommandsContext);
    let strangers: [(&str, Change); 3] = [
        ("a child agent", |ccx| {
            ccx.background_agent_id = Some("agent".into())
        }),
        ("a restricted child", |ccx| {
            ccx.child_tool_ceiling = Some(crate::subchat::ToolsPolicy::All)
        }),
        ("a subchat", |ccx| ccx.subchat_depth = 1),
    ];
    for (who, change) in strangers {
        for (args, reason) in [
            (json!({"name": "ide:lint"}), NOT_LENT),
            (
                json!({"name": "ide:lint", "resource": "tools.md"}),
                "Only the chat itself can read the files of its editor's skills",
            ),
        ] {
            let ccx = engine.context("chat").await;
            change(&mut *ccx.lock().await);
            let refused = engine.load_in(ccx, args).await.map(|_| ());
            assert_eq!(refused, Err(reason.into()), "{who}");
        }
    }
}

#[tokio::test]
async fn the_files_a_lent_skill_refers_to_can_be_read_and_no_others() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "lint", "", "Read reference/tools.md.");
    engine.skill("lent", "notebook", "", "Run cells.");
    let skills = "lent/.agents/skills";
    engine.write(&format!("{skills}/lint/reference/tools.md"), "Tools");
    engine.write("lent/secret.md", "secret");
    engine.write("outside/secret.md", "secret");
    #[cfg(unix)]
    for (target, link) in [
        ("outside", format!("{skills}/lint/linked")),
        ("outside/secret.md", format!("{skills}/lint/linked.md")),
    ] {
        let path = |name: &str| engine.dir.path().join(name);
        std::os::unix::fs::symlink(path(target), path(&link)).unwrap();
    }
    engine.lend_skills("chat", &[&folder]).await;
    let read = |file: &str| engine.load("chat", json!({"name": "lint", "resource": file}));
    let refused = read("reference/tools.md").await.unwrap_err();
    assert_eq!(refused, "Load 'ide:lint' before reading its files");
    engine.load("chat", json!({"name": "lint"})).await.unwrap();

    let skill = dunce::canonicalize(engine.dir.path().join(skills).join("lint")).unwrap();
    let absolute = skill.join("reference/tools.md");
    for file in [
        "reference/tools.md",
        "./reference//tools.md#parameters",
        "reference/../reference/tools.md",
        absolute.to_str().unwrap(),
    ] {
        let message = read(file).await.unwrap();
        assert_eq!(message.content.content_text_only(), "Tools", "{file}");
        assert_eq!(message.extra["result_sources"], json!([absolute]), "{file}");
    }
    let sibling = read("../notebook/SKILL.md").await.unwrap();
    assert!(sibling.content.content_text_only().contains("Run cells."));

    for file in [
        "missing.md",
        "reference",
        "linked/secret.md",
        "linked.md",
        "../../../secret.md",
        "../../../../outside/secret.md",
        "/etc/hosts",
        "C:\\secret.md",
        "https://example.com/tools.md",
        "",
    ] {
        let refused = read(file).await.unwrap_err();
        assert!(refused.contains(&format!("'{file}'")), "{file}: {refused}");
    }
    let builtin = json!({"name": "builtin:capability:refact-goals", "resource": "SKILL.md"});
    let refused = engine.load("chat", builtin).await.unwrap_err();
    assert!(refused.contains("is neither"), "{refused}");
}

#[tokio::test]
async fn privacy_rules_hide_lent_skills_and_their_files() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "lint", "", "Read tools.md.");
    engine.skill("lent", "private", "", "Hidden.");
    let skills = "lent/.agents/skills";
    engine.write(&format!("{skills}/lint/tools.md"), "Tools");
    engine.write(&format!("{skills}/lint/private.md"), "Hidden.");
    engine.lend_skills("chat", &[&folder]).await;
    engine.load("chat", json!({"name": "lint"})).await.unwrap();
    let policy = "privacy_rules:\n  blocked: ['**/private/**', '**/private.md']\n";
    std::fs::write(engine.app.paths.config_dir.join("privacy.yaml"), policy).unwrap();
    crate::privacy::reload_privacy(engine.gcx().clone())
        .await
        .unwrap();
    let (offered, ..) = engine.skills("chat").await;
    assert_eq!(offered, ["ide:lint"]);
    let read = |file: &str| engine.load_text("chat", json!({"name": "lint", "resource": file}));
    assert_eq!(read("tools.md").await, Ok("Tools".into()));
    assert!(read("private.md").await.is_err());
}

#[tokio::test]
async fn the_user_loads_a_lent_skill_with_a_slash() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "lint", "", "Lint $ARGUMENTS.");
    engine.skill("lent", "hidden", "user-invocable: false", "Hidden.");
    engine.write("lent/.agents/skills/bad/SKILL.md", "---\nname: [\n---\n");
    let grant = engine.lend_skills("chat", &[&folder]).await;
    let expand = |text: &'static str| async {
        let expanded = expand_slash_command(engine.app.clone(), text, None, "chat").await?;
        Ok(expanded.map(|expanded| {
            let skill = expanded.skill_to_activate.unwrap();
            (expanded.expanded_text, skill.pin.id, skill.instructions)
        }))
    };
    let expected = |text: &str, body: &str| Ok(Some((text.into(), "ide:lint".into(), body.into())));
    for text in ["/ide:lint a.py", "/lint a.py"] {
        assert_eq!(expand(text).await, expected("a.py", "Lint a.py."), "{text}");
    }
    assert_eq!(
        expand("Now /lint").await,
        expected(
            "Now Follow the instructions from the ide:lint skill.",
            "Lint ."
        )
    );
    assert_eq!(expand("Compare /etc/hosts with /tmp").await, Ok(None));

    let refused = |reason: &str| Err(reason.to_owned());
    let malformed = "The skill has malformed frontmatter.";
    assert_eq!(expand("/ide:bad a.py").await, refused(malformed));
    let hidden = "The pack disables slash invocation.";
    assert_eq!(expand("/ide:hidden a.py").await, refused(hidden));
    let other = expand_slash_command(engine.app.clone(), "/ide:lint", None, "other").await;
    assert_eq!(other.err(), Some(NOT_LENT.into()));
    let _clock = stop_the_clock();
    let silence = Silence::of(&folder);
    let expanded = outlast(&silence, expand("/ide:lint a.py")).await;
    assert_eq!(expanded, refused(TOO_SLOW));
    drop(silence);
    engine.release("chat", &grant).await;
    assert_eq!(expand(" /ide:lint a.py").await, refused(NOT_LENT));
    for mention in ["Why did /ide:lint fail?", "/lint a.py", "/ide a.py"] {
        assert_eq!(expand(mention).await, Ok(None), "{mention}");
    }
}

#[tokio::test]
async fn what_is_wrong_with_a_lent_folder_is_in_the_status() {
    let engine = Engine::new().await;
    engine.open_chat(&thread("chat")).await;
    let folder = engine.skill("lent", "good", "", "Works.");
    let other = engine.skill("other", "good", "", "Differs.");
    engine.write("lent/.agents/skills/bad/SKILL.md", "---\nname: [\n---\n");
    for i in 0..64 {
        engine.skill("huge", &format!("skill-{i}"), "", "");
    }
    let huge = engine.dir.path().join("huge");
    let missing = engine.dir.path().join("missing");
    engine
        .lend_skills("chat", &[&folder, &other, &huge, &missing])
        .await;
    let (offered, _, problems) = engine.skills("chat").await;
    assert_eq!(offered, ["ide:good"]);
    assert_eq!(
        problems,
        [
            "Skills lent by the editor: The source exceeded the resolver limit.",
            "ide:bad: The skill has malformed frontmatter.",
            "ide:good: The editor lends a second skill with this ID, which is not used.",
        ]
    );
}
