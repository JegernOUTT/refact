//! Files and folders that the user mentions in the text of a prompt.

use super::air::{air, another};
use super::*;
use crate::testing::TempFolder;

/// Opens a session in the project of these tests, which the editor knows as `cwd`.
async fn working_in(
    folder: &TempFolder,
    cwd: PathBuf,
    client: Value,
) -> (Editor, String, FakeChat) {
    for file in ["main.py", "src/util.py", "my docs/read me.md"] {
        let file = folder.0.join("project").join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
    }
    let engine = FakeEngine::new(folder.0.join("project"));
    let mut editor = Editor::start_with(engine, client).await;
    let request = json!({"cwd": cwd, "mcpServers": []});
    let answer = editor.call("session/new", request).await;
    let session = answer["result"]["sessionId"].as_str();
    let session = session.unwrap_or_else(|| panic!("{answer}")).to_owned();
    let chat = editor.engine.chat(0);
    editor.quiet().await;
    (editor, session, chat)
}

fn texts(texts: &[&str]) -> Value {
    let block = |text: &&str| json!({"type": "text", "text": text});
    texts.iter().map(block).collect()
}

/// What JetBrains Air 2026.3.2 sent for files, a folder, a commit, symbols and a selection. A folder
/// that was chosen has a slash: `@src` was typed.
#[tokio::test(start_paused = true)]
async fn mentions_in_the_text_become_what_links_become() {
    for client in [air(), another()] {
        let folder = TempFolder::new();
        let root = folder.0.join("project");
        let (mut editor, session, chat) = working_in(&folder, root.clone(), client).await;
        let root = root.display();
        let commit = "context: renderer=vcsCommits title=Commits source=manualVcs project=/p\ncommits:\n644784cd\n\n";
        let symbol =
            "context: renderer=symbol title=Symbol project=/p\nsymbol: twice at /p/src/util.py:1";
        let code = "@symbol:twice-2 \n```Python\n@main.py\ndef twice(x):\n    return 2 * x\n```\n Say hello\n\n";
        let prompts = [
            (
                texts(&["Say hello A @main.py B @src/util.py C @`my docs/read me.md` D @src"]),
                format!("Say hello A @file {root}/main.py B @file {root}/src/util.py C @file file://{root}/my%20docs/read%20me.md D @src"),
            ),
            (
                texts(&["@commit:644784cd \n@symbol:twice @src/  Say hello\n\n", commit, symbol]),
                format!("@commit:644784cd \n@symbol:twice @tree {root}/src  Say hello\n\n{commit}{symbol}"),
            ),
            (
                texts(&[&format!("@src/util.py {code}"), symbol]),
                format!("@file {root}/src/util.py {code}{symbol}"),
            ),
        ];
        for (index, (prompt, expected)) in prompts.into_iter().enumerate() {
            let prompt = json!({"sessionId": session, "prompt": prompt});
            let prompt = editor.request("session/prompt", prompt);
            let sent = editor.command(&chat, "user_message", index).await;
            assert_eq!(sent["content"], expected);
            chat.complete(sent["client_request_id"].as_str().unwrap());
            editor.response(prompt).await;
        }
    }
}

/// The user chose the link in the editor, but the rest of the text may be pasted.
#[tokio::test(start_paused = true)]
async fn a_link_counts_outside_of_the_project_and_its_file_is_attached_once() {
    let folder = TempFolder::new();
    let root = folder.0.join("project");
    let (mut editor, session, chat) = working_in(&folder, root.clone(), another()).await;
    let outside = folder.0.join("outside.md");
    std::fs::write(&outside, "").unwrap();
    let link = |path: &std::path::Path| {
        let uri = url::Url::from_file_path(path).unwrap();
        json!({"type": "resource_link", "uri": uri, "name": "a file"})
    };
    let text = |text: &str| json!({"type": "text", "text": text});
    let embedded = json!({"type": "resource", "resource": {
        "uri": url::Url::from_file_path(root.join("src/util.py")).unwrap(), "text": "unsaved",
    }});
    let prompt = json!([
        link(&outside),
        text(" unlike @../outside.md. See "),
        link(&root.join("main.py")),
        embedded,
        text(", @main.py and @src/util.py"),
    ]);
    let prompt = json!({"sessionId": session, "prompt": prompt});
    editor.request("session/prompt", prompt);
    let sent = editor.command(&chat, "user_message", 0).await;
    let (outside, root) = (outside.display(), root.display());
    assert_eq!(
        sent["content"],
        format!("@file {outside} unlike @../outside.md. See @file {root}/main.py [@util.py](file://{root}/src/util.py), @main.py and @src/util.py")
    );
    assert_eq!(sent["context_files"][0]["file_content"], "unsaved");
}

/// The engine writes into the chat what it could not attach, for the model.
#[tokio::test(start_paused = true)]
async fn the_user_is_told_what_could_not_be_attached() {
    let title = "Not everything in the message could be attached";
    let notices = json!({"session": {"notices": {}}});
    for client in [air(), another(), notices] {
        let folder = TempFolder::new();
        let root = folder.0.join("project");
        let (mut editor, session, chat) = working_in(&folder, root, client).await;
        let from = editor.log.len();
        let prompt = editor.prompt(&session, "Compare @src/ with @main.py");
        let id = editor.sent(&chat, 0).await;
        chat.add(json!({"message_id": "n1", "role": "plain_text", "content": "util.py [0B]"}));
        chat.add(
            json!({"message_id": "n2", "role": "plain_text", "error_info": {"title": title},
            "content": "`@file /p/main.py`: a rule forbids it"}),
        );
        chat.answer("a1", "Only the folder is here");
        chat.complete(&id);
        let answer = editor.response(prompt).await;
        assert_eq!(answer["result"], json!({"stopReason": "end_turn"}));
        editor.quiet().await;
        let told: Vec<_> = editor.log[from..].iter().map(Value::to_string).collect();
        let telling = |what: &str| {
            let telling = told
                .iter()
                .enumerate()
                .filter(|(_, told)| told.contains(what));
            telling.map(|(index, _)| index).collect::<Vec<_>>()
        };
        assert_eq!(telling(title).len(), 1, "{told:?}");
        assert_eq!(telling("a rule forbids it"), telling(title), "{told:?}");
        assert!(telling(title) < telling("Only the folder is here"));
        assert!(telling("util.py [0B]").is_empty(), "{told:?}");
    }
}

/// Air names the file of a pasted screenshot and sends the picture too.
#[tokio::test(start_paused = true)]
async fn a_pasted_screenshot_is_sent_once() {
    let folder = TempFolder::new();
    let root = folder.0.join("project");
    let (mut editor, session, chat) = working_in(&folder, root, air()).await;
    let file = folder.0.join("AIR_Screenshot_2026-12-23_14-00-10.png");
    std::fs::write(&file, b"\x89PNG\r\n\x1a\n\0\0").unwrap();
    let uri = url::Url::from_file_path(&file).unwrap();
    let name = format!("@{}", file.display());
    let prompt = json!([
        {"type": "text", "text": name},
        {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=", "uri": uri},
        {"type": "text", "text": " \nWhat is wrong here?"},
    ]);
    let prompt = json!({"sessionId": session, "prompt": prompt});
    editor.request("session/prompt", prompt);
    let sent = editor.command(&chat, "user_message", 0).await;
    let picture = json!({"url": "data:image/png;base64,iVBORw0KGgo="});
    let expected = json!([
        {"type": "text", "text": name},
        {"type": "image_url", "image_url": picture},
        {"type": "text", "text": " \nWhat is wrong here?"},
    ]);
    assert_eq!(sent["content"], expected);
    assert_eq!(sent["context_files"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn mentions_work_in_steering_in_prompts_that_wait_and_in_commands() {
    let folder = TempFolder::new();
    let root = folder.0.join("project");
    let (mut editor, session, chat) = working_in(&folder, root.clone(), air()).await;
    let root = root.display();
    let release = editor.engine.backend.hold(Method::Post, COMMANDS);
    editor.request(
        "session/set_mode",
        json!({"sessionId": session, "modeId": "plan"}),
    );
    editor.prompt(&session, "/review @main.py for bugs");
    a_moment().await;
    assert!(
        chat.commands("user_message").is_empty(),
        "it waits for the mode"
    );
    release.cancel();
    let sent = editor.command(&chat, "user_message", 0).await;
    assert_eq!(
        sent["content"],
        format!("/review @file {root}/main.py for bugs")
    );
    chat.save(sent["client_request_id"].as_str().unwrap());

    let steering = json!({"sessionId": session, "prompt": texts(&["And @src/util.py"])});
    editor.call("_session/steering", steering).await;
    let sent = editor.command(&chat, "user_message", 1).await;
    assert_eq!(sent["content"], format!("And @file {root}/src/util.py"));
}

/// The answer is no message for the model, so nothing would read the file.
#[tokio::test(start_paused = true)]
async fn an_answer_to_a_printed_question_stays_as_it_was_typed() {
    let folder = TempFolder::new();
    let root = folder.0.join("project");
    let (mut editor, session, chat) = working_in(&folder, root, json!({})).await;
    let prompt = editor.prompt(&session, "Do it");
    let id = editor.sent(&chat, 0).await;
    chat.save(&id);
    chat.call_tools("a1", &[("q", "ask_questions", json!({}))]);
    chat.wait_on(&id, Some("question"));
    let question = json!([{"id": "q1", "type": "free_text", "text": "Which file?"}]);
    chat.ask("q", 42, question);
    editor.response(prompt).await;
    editor.prompt(&session, "Take @main.py");
    let body = editor.command(&chat, "submit_question_response", 0).await;
    assert!(
        body["response"].to_string().contains("Take @main.py"),
        "{body}"
    );
}

/// The editor calls the project by the name of a link, and Refact by its own.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_mention_is_found_by_the_name_that_the_editor_knows() {
    let folder = TempFolder::new();
    let (root, link) = (folder.0.join("project"), folder.0.join("link"));
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(&root, &link).unwrap();
    let (mut editor, session, chat) = working_in(&folder, link.clone(), air()).await;
    editor.prompt(&session, &format!("@{}/main.py and @src/", link.display()));
    let sent = editor.command(&chat, "user_message", 0).await;
    let root = root.display();
    assert_eq!(
        sent["content"],
        format!("@file {root}/main.py and @tree {root}/src")
    );
}
