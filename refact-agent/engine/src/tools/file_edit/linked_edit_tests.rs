//! The file tools of a chat that an editor serves.

use std::path::Path;
use std::time::Duration;

use serde_json::json;

use crate::call_validation::{ChatContent, ChatMessage};
use crate::chat::tools::redact_tool_message_urls;
use crate::editor_link::tests::{deliver, Chat, Editor, OnWrite, Workspace};
use crate::editor_link::{refuse_known_unsaved, MAX_TEXT_BYTES};
use crate::file_activity::{publish_script_reads, publish_visible_reads};
use crate::python_tool::{result_artifact, workspace::PythonWorkspace};
use crate::tools::file_edit::tool_apply_patch::ToolApplyPatch;
use crate::tools::file_edit::tool_create_textdoc::ToolCreateTextDoc;
use crate::tools::file_edit::tool_undo_textdoc::ToolUndoTextDoc;
use crate::tools::tool_cat::ToolCat;
use crate::tools::tool_mv::ToolMv;
use crate::tools::tool_rm::ToolRm;

const NOT_SAVED: &str = "has not saved it to disk yet";
const UNKNOWN: &str = "Nobody knows whether";
const NOT_FINISHED: &str = "has not finished an earlier write";
const LATE: &str = "Zed still shows an earlier version";
const JUST_CHANGED: &str = "was changed in Zed";
const UNREAD: &str = "has not read both texts";
const CONFIG: String = String::new();

fn disk(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn cat() -> ToolCat {
    ToolCat {
        config_path: CONFIG,
    }
}

async fn undo(chat: &Chat, path: &Path) -> Result<String, String> {
    let undo = ToolUndoTextDoc {
        config_path: CONFIG,
    };
    chat.call(undo, json!({"path": path})).await
}

async fn patch(chat: &Chat, body: &str) -> Result<String, String> {
    let patch = ToolApplyPatch {
        config_path: CONFIG,
    };
    let text = format!("*** Begin Patch\n{body}*** End Patch");
    chat.call(patch, json!({"patch": text})).await
}

/// A part of a patch that turns the line "one" into "two".
fn update_one(name: &str) -> String {
    format!("*** Update File: {name}\n@@\n-one\n+two\n")
}

async fn create(chat: &Chat, path: &Path, content: &str) -> Result<String, String> {
    let create = ToolCreateTextDoc {
        config_path: CONFIG,
    };
    chat.call(create, json!({"path": path, "content": content}))
        .await
}

async fn rm(chat: &Chat, path: &Path) -> Result<String, String> {
    let rm = ToolRm {
        config_path: CONFIG,
    };
    chat.call(rm, json!({"path": path, "recursive": true}))
        .await
}

async fn mv(chat: &Chat, from: &Path, to: &Path) -> Result<String, String> {
    let mv = ToolMv {
        config_path: CONFIG,
    };
    chat.call(mv, json!({"source": from, "destination": to}))
        .await
}

/// The user saves, and the link has done what it does about that.
async fn user_saves(ws: &Workspace, editor: &Editor, path: &Path) {
    editor.saves(path);
    ws.watcher_reports(path).await;
    link_is_done(editor).await;
}

async fn link_is_done(editor: &Editor) {
    let done = async {
        while editor.is_being_asked() {
            tokio::task::yield_now().await;
        }
    };
    let limit = Duration::from_secs(30);
    tokio::time::timeout(limit, done).await.unwrap();
}

/// Waiting for a file lock takes real time, so the clock must not stand still afterwards.
async fn time_passes(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

async fn linked(ws: &Workspace) -> (Chat, Editor) {
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root);
    (chat, editor)
}

#[tokio::test]
async fn linked_edit_preserves_unsaved_user_text() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "one\ntwo\nunsaved\n");

    let error = chat.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains("has not read"), "{error}");
    let error = create(&chat, &file, "all new\n").await.unwrap_err();
    assert!(error.contains("has not read"), "{error}");
    assert_eq!(editor.writes(), []);

    // Nothing tells whether the user typed this or the editor missed a change on disk.
    let shown = chat.cat(&file).await;
    assert!(shown.contains("3 | unsaved"), "{shown}");
    assert!(shown.contains("not known which is newer"), "{shown}");
    let result = chat.edit(&file, "one", "1").await.unwrap();
    assert!(result.contains("1 | 1"), "{result}");
    assert!(!result.contains(NOT_SAVED), "{result}");
    assert_eq!(disk(&file), "1\ntwo\nunsaved\n");

    editor.types(&file, "1\ntwo\nmore\n");
    let error = chat.edit(&file, "two", "2").await.unwrap_err();
    assert!(
        error.contains("changed since this chat last wrote it"),
        "{error}"
    );
    assert_eq!(editor.shows(&file).unwrap(), "1\ntwo\nmore\n");
    let shown = chat.cat(&file).await;
    assert!(shown.contains("has unsaved changes in Zed"), "{shown}");
}

fn command_writes(file: &Path, text: &str) {
    std::fs::write(file, text).unwrap();
}

#[tokio::test]
async fn edit_after_a_command_keeps_what_the_command_wrote() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let unread = ws.file("b.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    // Another chat had the editor open this file.
    editor.types(&unread, "one\ntwo\n");
    for file in [&file, &unread] {
        command_writes(file, "one\ntwo\nformatted\n");
    }
    // As without an editor, the chat has to see the result of the command first.
    let error = chat.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains("changed since this chat"), "{error}");
    let shown = chat.cat(&file).await;
    assert!(shown.contains("3 | formatted"), "{shown}");
    assert!(!shown.contains("Zed"), "{shown}");
    for file in [&file, &unread] {
        chat.edit(file, "one", "1").await.unwrap();
        assert_eq!(disk(file), "1\ntwo\nformatted\n");
    }
    assert_eq!(editor.writes().len(), 2);
}

#[tokio::test]
async fn editor_that_does_not_reload_a_file_is_passed_by() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    let other = Chat::new(&ws.gcx).await;
    chat.cat(&file).await;
    editor.reloads(false);
    command_writes(&file, "one\ntwo\nformatted\n");
    let shown = chat.cat(&file).await;
    assert!(shown.contains("3 | formatted"), "{shown}");
    assert!(shown.contains(LATE), "{shown}");
    let result = chat.edit(&file, "one", "1").await.unwrap();
    assert!(result.contains(LATE), "{result}");
    chat.edit(&file, "two", "2").await.unwrap();
    assert_eq!(disk(&file), "1\n2\nformatted\n");
    other.edit(&file, "2", "2b").await.unwrap();
    assert_eq!(editor.writes(), []);

    // As soon as the user types into the old text, both sides have something to lose.
    editor.types(&file, "one\ntwo\ntyped\n");
    for refusal in [
        chat.edit(&file, "one", "1").await,
        rm(&chat, &file).await,
        other.edit(&file, "2b", "2c").await,
    ] {
        refusal.unwrap_err();
    }
    assert_eq!(disk(&file), "1\n2b\nformatted\n");
}

#[tokio::test]
async fn edit_waits_until_the_chat_has_seen_what_both_sides_changed() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    editor.types(&file, "one\ntwo\nunsaved\n");
    command_writes(&file, "one\ntwo\nformatted\n");
    let update = "*** Update File: a.rs\n@@\n-one\n+1\n";
    for refusal in [
        chat.edit(&file, "one", "1").await,
        create(&chat, &file, "all new\n").await,
        patch(&chat, update).await,
    ] {
        let error = refusal.unwrap_err();
        assert!(error.contains("has not read both texts"), "{error}");
    }
    assert_eq!(disk(&file), "one\ntwo\nformatted\n");
    assert_eq!(editor.shows(&file).unwrap(), "one\ntwo\nunsaved\n");
    assert_eq!(editor.writes(), []);

    let shown = chat.cat(&file).await;
    assert!(shown.contains("an edit starts from it"), "{shown}");
    let lists = "Lines only on disk, which are lost unless the edit brings them in:\n  \
                 3 | formatted\nLines only in Zed:\n  3 | unsaved\n";
    assert!(shown.contains(lists), "{shown}");

    // What the chat has seen counts only as long as it is true.
    command_writes(&file, "one\ntwo\nformatted again\n");
    let error = chat.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains("has not read both texts"), "{error}");
    chat.cat(&file).await;
    editor.types(&file, "one\ntwo\nunsaved\nmore\n");
    let error = chat.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains("changed since this chat"), "{error}");

    chat.cat(&file).await;
    chat.edit(&file, "unsaved", "unsaved\nformatted again")
        .await
        .unwrap();
    let both = "one\ntwo\nunsaved\nformatted again\nmore\n";
    assert_eq!(disk(&file), both);
}

/// The model gets only the error, so it does not know what a command wrote into the file.
#[tokio::test]
async fn difference_that_a_failed_cat_kept_to_itself_still_stops_the_edit() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let limit = crate::runtime_settings::current().cat_max_file_bytes;
    let large = ws.file("large.txt", "x".repeat(limit + 1));
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    editor.types(&file, "one\ntwo\nunsaved\n");
    chat.cat(&file).await;
    command_writes(&file, "one\ntwo\nfrom a command\n");
    let error = chat.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains("has not read both texts"), "{error}");

    let paths = format!("{},{}", file.display(), large.display());
    let told = chat.call(cat(), json!({"paths": paths})).await;
    let told = told.unwrap_err();
    assert!(!told.contains("from a command"), "{told}");
    let result = chat.edit(&file, "one", "1").await;
    assert!(disk(&file).contains("from a command"), "{result:?}");
}

/// The user stops the chat, the result becomes a file that the model may read, a script prints only
/// a part of it, a secret in it is masked, or the provider does not take a request of this length.
#[tokio::test]
async fn difference_that_did_not_reach_the_chat_still_stops_the_edit() {
    let ws = Workspace::new().await;
    let (chat, editor) = linked(&ws).await;
    let kept = ws.outside("s.json", "");
    let workspace = PythonWorkspace::from_trajectory(&kept, "s", kept.with_file_name("key"));
    let from_a_command = "one\nsame\nsame\nhttps://user:secret@host/\n";
    let fates = [
        ("dropped", false),
        ("replaced", false),
        ("without its end", false),
        ("without its beginning", false),
        ("without one of two equal lines", false),
        ("masked", false),
        ("omitted", false),
        ("without the lines of the editor", true),
        ("delivered backwards", true),
    ];
    let (ws, chat, editor, workspace) = (&ws, &chat, &editor, &workspace);
    // Each of them waits for the editor to come to rest, so they do that side by side.
    let cases = fates.map(|(fate, told)| async move {
        let file = ws.file(&format!("{fate}.rs"), "one\n");
        chat.cat(&file).await;
        editor.types(&file, "one\nunsaved\n");
        chat.cat(&file).await;
        command_writes(&file, from_a_command);
        let looks = chat.execute(cat(), json!({"paths": file}));
        let mut messages = looks.await.unwrap();
        let mut texts = messages.iter_mut().filter_map(|it| match &mut it.content {
            ChatContent::SimpleText(text) => Some(text),
            _ => None,
        });
        let text = texts.next().unwrap();
        let last_line = text.find("\n  4 | https").unwrap();
        match fate {
            "without its end" => text.truncate(last_line),
            "without the lines of the editor" => {
                text.truncate(text.find("Lines only in Zed").unwrap());
            }
            "without its beginning" => *text = text.split_off(last_line),
            "without one of two equal lines" => *text = text.replacen("\n  3 | same", "", 1),
            "dropped" => messages.clear(),
            "replaced" => result_artifact::publish(workspace, &mut messages)
                .await
                .unwrap(),
            "masked" => {
                messages.iter_mut().for_each(redact_tool_message_urls);
                let leaks = |it: &ChatMessage| it.content.content_text_only().contains("secret");
                assert!(!messages.iter().any(leaks));
            }
            "omitted" => {
                publish_visible_reads(&mut messages);
                messages.insert(0, ChatMessage::new("user".into(), "Hi".into()));
                assert!(result_artifact::omit_heaviest_output(&mut messages));
            }
            _ => messages.reverse(),
        }
        deliver(messages);
        let result = chat.edit(&file, "one", "1").await;
        assert_eq!(result.is_ok(), told, "{fate}: {result:?}");
        if !told {
            let error = result.unwrap_err();
            assert!(error.contains(UNREAD), "{fate}: {error}");
            assert!(error.contains("ask the user to save"), "{fate}: {error}");
            assert_eq!(disk(&file), from_a_command, "{fate}");
            chat.cat(&file).await;
            chat.edit(&file, "one", "1").await.unwrap();
        }
    });
    futures::future::join_all(cases).await;
}

/// A command may write the same lines into several files, and a script may print about one of them.
#[tokio::test]
async fn difference_in_one_file_says_nothing_about_another() {
    let ws = Workspace::new().await;
    let (chat, editor) = linked(&ws).await;
    let files = ["a.rs", "b.rs"].map(|name| ws.file(name, "one\nfrom a command\n"));
    let (mut printed, mut reads) = (String::new(), Vec::new());
    for file in &files {
        editor.types(file, "one\nunsaved\n");
        let looks = chat.execute(cat(), json!({"paths": file}));
        for mut message in looks.await.unwrap() {
            reads.append(&mut message.pending_reads);
            if file == &files[0] {
                printed.push_str(&message.content.content_text_only());
            }
        }
    }
    let mut script = ChatMessage::new("tool".into(), printed);
    script.pending_reads = publish_script_reads(reads);
    deliver(vec![script]);
    chat.edit(&files[0], "one", "1").await.unwrap();
    let error = chat.edit(&files[1], "one", "1").await.unwrap_err();
    assert!(error.contains(UNREAD), "{error}");
    assert_eq!(disk(&files[1]), "one\nfrom a command\n");
}

/// Editors show line feeds, whatever the file has.
#[tokio::test]
async fn difference_in_a_file_with_other_line_endings_can_be_settled() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\r\nfrom a command\r\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "one\nunsaved\n");
    chat.edit(&file, "one", "1").await.unwrap_err();
    let shown = chat.cat(&file).await;
    assert!(shown.contains("\n  2 | from a command\n"), "{shown}");
    chat.edit(&file, "one", "1").await.unwrap();
    assert_eq!(editor.shows(&file).unwrap(), "1\nunsaved\n");
}

#[tokio::test]
async fn what_one_chat_was_told_does_not_count_for_another() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    let (other, same) = linked(&ws).await;
    for editor in [&editor, &same] {
        editor.types(&file, "one\nunsaved\n");
    }
    chat.cat(&file).await;
    let error = other.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains(UNREAD), "{error}");
    chat.edit(&file, "one", "1").await.unwrap();
}

#[tokio::test]
async fn empty_text_counts_as_read_only_when_the_chat_was_told() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    editor.types(&file, "");
    let looks = chat.execute(cat(), json!({"paths": file}));
    drop(looks.await.unwrap());
    let error = create(&chat, &file, "two\n").await.unwrap_err();
    assert!(error.contains("changed since this chat"), "{error}");
    chat.cat(&file).await;
    create(&chat, &file, "two\n").await.unwrap();
    assert_eq!(disk(&file), "two\n");
}

#[tokio::test]
async fn long_difference_is_shown_in_full() {
    let ws = Workspace::new().await;
    let lines: String = (1..100).map(|line| format!("line {line}\n")).collect();
    let file = ws.file("a.rs", format!("one\n{}\n{lines}", "x".repeat(300)));
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "one\ntwo");
    let shown = chat.cat(&file).await;
    let long_line = format!("\n  2 | {}\n", "x".repeat(300));
    assert!(shown.contains(&long_line), "{shown}");
    assert!(shown.contains("\n  101 | line 99\n"), "{shown}");
    assert!(
        shown.contains("\n  2 | two (no newline at the end)"),
        "{shown}"
    );
    chat.edit(&file, "one", "1").await.unwrap();
}

/// Neither may the edit lose what the chat has not seen, nor may the chat run in circles.
#[tokio::test]
async fn difference_that_is_too_long_to_show_is_left_to_the_user() {
    let ws = Workspace::new().await;
    let many_lines = "from a command\n".repeat(10_000);
    let short_lines = "\n".repeat(20_000);
    let long_line = "é".repeat(100_000);
    let (chat, editor) = linked(&ws).await;
    for (name, text) in [
        ("lines.rs", many_lines),
        ("short.rs", short_lines),
        ("line.rs", long_line),
    ] {
        let file = ws.file(name, &text);
        editor.types(&file, "one\n");
        let shown = chat.cat(&file).await;
        assert!(shown.len() < 64 * 1024, "{}", shown.len());
        assert!(
            shown.contains("Ask the user to save the file in Zed"),
            "{shown}"
        );
        let error = chat.edit(&file, "one", "1").await.unwrap_err();
        assert!(error.contains(UNREAD), "{error}");
        assert_eq!(disk(&file), text);
        editor.saves(&file);
        chat.edit(&file, "one", "1").await.unwrap();
        assert_eq!(disk(&file), "1\n");
    }
}

/// The user saves and types on, all between two calls of the agent.
#[tokio::test]
async fn text_typed_after_a_save_is_unsaved_and_can_be_edited() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    editor.types(&file, "one\ntwo\nsaved\n");
    user_saves(&ws, &editor, &file).await;
    editor.types(&file, "one\ntwo\nsaved\ntyped\n");

    // It was the link that looked, not the chat.
    let error = chat.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains("changed since this chat"), "{error}");
    let shown = chat.cat(&file).await;
    assert!(shown.contains("4 | typed"), "{shown}");
    assert!(shown.contains("has unsaved changes in Zed"), "{shown}");
    chat.edit(&file, "one", "1").await.unwrap();
    assert_eq!(disk(&file), "1\ntwo\nsaved\ntyped\n");
}

/// The editor loads what a command wrote, a moment later, and then the user types.
#[tokio::test]
async fn text_typed_into_the_version_of_a_command_is_unsaved() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    command_writes(&file, "one\ntwo\nformatted\n");
    ws.watcher_reports(&file).await;
    link_is_done(&editor).await;
    editor.types(&file, "one\ntwo\nformatted\ntyped\n");
    let shown = chat.cat(&file).await;
    assert!(shown.contains("4 | typed"), "{shown}");
    assert!(shown.contains("has unsaved changes in Zed"), "{shown}");
}

#[tokio::test]
async fn version_that_the_user_went_back_to_is_unsaved_and_can_be_edited() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    editor.types(&file, "one\ntwo\nsaved\n");
    user_saves(&ws, &editor, &file).await;
    editor.types(&file, "one\ntwo\n");

    let shown = chat.cat(&file).await;
    assert!(!shown.contains("3 | saved"), "{shown}");
    assert!(shown.contains("has unsaved changes in Zed"), "{shown}");
    chat.edit(&file, "one", "1").await.unwrap();
    assert_eq!(disk(&file), "1\ntwo\n");
}

/// The command comes so soon after the save that the link had no time to look.
#[tokio::test]
async fn file_that_a_command_brings_back_is_not_overwritten_with_the_users_version() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    editor.types(&file, "one\ntwo\nsaved\n");
    editor.saves(&file);
    command_writes(&file, "one\ntwo\n");

    let shown = chat.cat(&file).await;
    assert!(!shown.contains("saved"), "{shown}");
    chat.edit(&file, "one", "1").await.unwrap();
    assert_eq!(disk(&file), "1\ntwo\n");
    assert_eq!(editor.shows(&file).unwrap(), "1\ntwo\n");
}

#[tokio::test]
async fn link_asks_once_about_many_changes_and_never_about_its_own_writes() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let never_shown = ws.file("b.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    editor.types(&file, "two\n");
    editor.saves(&file);
    command_writes(&never_shown, "two\n");
    let known = editor.asked().len();
    for _ in 0..20 {
        ws.watcher_reports(&file).await;
        ws.watcher_reports(&never_shown).await;
    }
    link_is_done(&editor).await;
    let asked: Vec<_> = editor.asked().split_off(known);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!((asked[0].op.as_str(), &asked[0].path), ("read_text", &file));

    chat.cat(&file).await;
    chat.edit(&file, "two", "three").await.unwrap();
    let known = editor.asked().len();
    ws.watcher_reports(&file).await;
    link_is_done(&editor).await;
    assert_eq!(editor.asked().len(), known);
}

/// Alone with the clock: a store that another test installs works on its own thread, and a paused
/// clock would run on while the edit waits for it.
#[serial_test::serial(file_provenance)]
#[tokio::test]
async fn silent_editor_holds_up_neither_the_watcher_nor_other_writers() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, mut editor) = linked(&ws).await;
    let other = Chat::new(&ws.gcx).await;
    chat.cat(&file).await;
    let known = editor.asked().len();
    editor.stops_answering_reads();
    command_writes(&file, "one\nfrom a command\n");
    // From here on time passes only while everybody waits. If the watcher or the other chat waited
    // for the editor, its time for an answer would run out.
    tokio::time::pause();
    ws.watcher_reports(&file).await;
    let limit = Duration::from_secs(1);
    tokio::time::timeout(limit, editor.is_asked_again(known))
        .await
        .unwrap();
    other.edit(&file, "one", "two").await.unwrap();
    assert!(editor.is_being_asked(), "nobody waited for the answer");
    assert_eq!(disk(&file), "two\nfrom a command\n");
}

#[tokio::test]
async fn new_link_does_not_trust_what_was_read_through_the_last_one() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "one\nunsaved\n");
    chat.cat(&file).await;
    editor.disconnects().await;
    command_writes(&file, "one\nformatted\n");
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root);
    editor.types(&file, "one\nunsaved\n");
    let error = chat.edit(&file, "one", "1").await.unwrap_err();
    assert!(error.contains("has not read both texts"), "{error}");
    assert_eq!(disk(&file), "one\nformatted\n");
}

/// What follows in a patch waits for the editor, and others go on working meanwhile.
#[tokio::test]
async fn file_that_changes_during_a_patch_is_left_alone() {
    let ws = Workspace::new().await;
    let (chat, mut editor) = linked(&ws).await;
    for (kind, typed) in itertools::iproduct!(["update", "delete", "move"], [false, true]) {
        let case = format!("{kind}-{}", if typed { "typed" } else { "saved" });
        // If it had loaded the saved file already, the update would be refused for that reason.
        editor.reloads(kind != "update");
        let names = ["a", "b", "c"].map(|name| format!("{case}-{name}.rs"));
        let [first, second, last] = names.each_ref().map(|name| ws.file(name, "one\n"));
        let name = &names[1];
        let operation = match kind {
            "update" => update_one(name),
            "delete" => format!("*** Delete File: {name}\n"),
            _ => format!("*** Update File: {name}\n*** Move to: {case}.rs\n@@\n-one\n+two\n"),
        };
        let body = [update_one(&names[0]), operation, update_one(&names[2])].concat();
        let patched = patch(&chat, &body);
        tokio::pin!(patched);
        tokio::select! {
            biased;
            _ = editor.receives_a_write() => {}
            early = &mut patched => panic!("{case}: {early:?}"),
        }
        let (on_disk, reason) = match kind {
            _ if !typed => ("one\nsaved\n", "was modified since last read"),
            "update" => ("one\n", JUST_CHANGED),
            _ => ("one\n", "has unsaved editor changes"),
        };
        if typed {
            editor.types(&second, "one\ntyped\n");
        } else {
            command_writes(&second, on_disk);
        }

        let error = patched.await.unwrap_err();
        let done = format!("after 1 of 3 operations (done: update {})", first.display());
        for part in [done.as_str(), reason] {
            assert!(error.contains(part), "{case}: {error}");
        }
        assert_eq!(disk(&first), "two\n", "{case}");
        assert_eq!(disk(&second), on_disk, "{case}");
        assert_eq!(disk(&last), "one\n", "{case}");
        assert!(!ws.root.join(format!("{case}.rs")).exists(), "{case}");
        if typed {
            assert_eq!(editor.shows(&second).unwrap(), "one\ntyped\n", "{case}");
        }
    }
}

/// Every tool reads the text before it writes, some even twice, and the user may type after that.
#[tokio::test]
async fn text_typed_while_a_tool_is_at_work_is_not_overwritten() {
    let ws = Workspace::new().await;
    let (chat, editor) = linked(&ws).await;
    for (tool, reads) in [("edit", 2), ("create", 2), ("patch", 2), ("undo", 1)] {
        let name = format!("{tool}.rs");
        let file = ws.file(&name, "zero\n");
        chat.edit(&file, "zero", "one").await.unwrap();
        let written = editor.writes().len();
        let typed = file.clone();
        editor.after_reads(reads, move |desk| desk.types(&typed, "one\ntyped\n"));
        let result = match tool {
            "edit" => chat.edit(&file, "one", "two").await,
            "create" => create(&chat, &file, "all new\n").await,
            "patch" => patch(&chat, &update_one(&name)).await,
            _ => undo(&chat, &file).await,
        };
        assert_eq!(
            editor.shows(&file).unwrap(),
            "one\ntyped\n",
            "{tool}: {result:?}"
        );
        let error = result.unwrap_err();
        assert!(error.contains(JUST_CHANGED), "{tool}: {error}");
        assert_eq!(editor.writes().len(), written, "{tool}");
        assert_eq!(disk(&file), "one\n", "{tool}");
    }
}

#[tokio::test]
async fn text_that_the_user_discards_during_an_edit_is_not_brought_back() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "one\nunsaved\n");
    chat.cat(&file).await;
    let discarded = file.clone();
    editor.after_reads(2, move |desk| desk.types(&discarded, "one\n"));
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(error.contains(JUST_CHANGED), "{error}");
    assert_eq!(editor.shows(&file).unwrap(), "one\n");
    assert_eq!(disk(&file), "one\n");
}

/// The editor shows an earlier version, so the edit goes to the disk. The user may still start to
/// type into that version, or the editor may load the file at last.
#[tokio::test]
async fn edit_on_disk_stops_only_when_the_user_types_into_the_earlier_version() {
    let ws = Workspace::new().await;
    let (chat, editor) = linked(&ws).await;
    for types in [true, false] {
        let file = ws.file(&format!("{types}.rs"), "one\n");
        chat.cat(&file).await;
        editor.reloads(false);
        command_writes(&file, "one\nfrom a command\n");
        chat.cat(&file).await;
        let opened = file.clone();
        editor.after_reads(2, move |desk| {
            if types {
                desk.types(&opened, "one\ntyped\n");
            } else {
                desk.reloads = true;
            }
        });
        let result = chat.edit(&file, "one", "two").await;
        assert_eq!(result.is_err(), types, "{result:?}");
        let first = if types { "one" } else { "two" };
        assert_eq!(disk(&file), format!("{first}\nfrom a command\n"));
        assert_eq!(editor.writes(), []);
    }
}

#[tokio::test]
async fn edit_is_not_sent_to_an_editor_that_no_longer_answers() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, mut editor) = linked(&ws).await;
    editor.after_reads(2, |desk| desk.answer_reads = false);
    let edit = chat.edit(&file, "one", "two");
    tokio::pin!(edit);
    tokio::select! {
        early = &mut edit => panic!("{early:?}"),
        _ = editor.is_asked_again(2) => {}
    }
    tokio::time::pause();
    let error = edit.await.unwrap_err();
    tokio::time::resume();
    assert!(error.contains("nothing was changed"), "{error}");
    assert_eq!(editor.writes(), []);
    assert_eq!(disk(&file), "one\n");
}

#[tokio::test]
async fn patch_that_stops_halfway_tells_what_it_has_done() {
    let ws = Workspace::new().await;
    let [first, second, third] = ["a.rs", "b.rs", "c.rs"].map(|name| ws.file(name, "one\n"));
    let (chat, mut editor) = linked(&ws).await;
    editor.on_write(OnWrite::KeepUnsaved);
    let body = ["a.rs", "b.rs", "c.rs"].map(update_one).concat();
    let patched = patch(&chat, &body);
    tokio::pin!(patched);
    tokio::select! {
        biased;
        _ = editor.receives_a_write() => {}
        early = &mut patched => panic!("{early:?}"),
    }
    editor.types(&second, "one\ntyped\n");
    let error = patched.await.unwrap_err();
    let [a, b, c] = [&first, &second, &third].map(|file| file.display());
    for part in [
        format!("stopped at {b} after 1 of 3 operations (done: update {a})"),
        format!("{b:?} {JUST_CHANGED}"),
        format!("Changed: [{a}, {b}]. Unchanged: [{c}]. Unknown: []."),
        // What became of the first file is as important as after a patch that worked.
        format!("{a:?}: Zed has the change, but {NOT_SAVED}"),
    ] {
        assert!(error.contains(&part), "{part}\n{error}");
    }
    assert_eq!(editor.writes().len(), 1);

    // The chat can take the first change back, and make the others after another look.
    undo(&chat, &first).await.unwrap();
    assert_eq!(editor.shows(&first).unwrap(), "one\n");
    chat.cat(&second).await;
    let body = ["b.rs", "c.rs"].map(update_one).concat();
    patch(&chat, &body).await.unwrap();
    assert_eq!(editor.shows(&second).unwrap(), "two\ntyped\n");
}

#[tokio::test]
async fn file_that_changes_right_after_an_edit_needs_a_fresh_read() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.reloads(false);
    editor.on_write(OnWrite::SaveBeforeCommand("two\nformatted\n"));
    let result = chat.edit(&file, "one", "two").await.unwrap();
    assert!(result.contains("changed at the same time"), "{result}");
    assert!(!result.contains(NOT_SAVED), "{result}");
    editor.reloads(true);
    editor.on_write(OnWrite::Save);
    let error = chat.edit(&file, "two", "three").await.unwrap_err();
    assert!(error.contains("has not seen what"), "{error}");
    chat.cat(&file).await;
    chat.edit(&file, "two", "three").await.unwrap();
    assert_eq!(disk(&file), "three\nformatted\n");
}

#[tokio::test]
async fn new_files_come_from_the_editor() {
    let ws = Workspace::new().await;
    let (chat, editor) = linked(&ws).await;
    let created = ws.root.join("src/created.rs");
    let added = ws.root.join("lib/added.rs");
    create(&chat, &created, "new\n").await.unwrap();
    let body = "*** Add File: lib/added.rs\n+one\n*** Update File: lib/added.rs\n@@\n-one\n+two\n";
    patch(&chat, body).await.unwrap();
    let written: Vec<_> = editor
        .writes()
        .into_iter()
        .map(|write| write.path)
        .collect();
    assert_eq!(written, [created.clone(), added.clone(), added.clone()]);
    assert_eq!(disk(&created), "new\n");
    assert_eq!(disk(&added), "two\n");
    // The chat knows its own file.
    chat.edit(&created, "new", "newer").await.unwrap();
    undo(&chat, &created).await.unwrap();
    undo(&chat, &created).await.unwrap();
    assert!(!created.exists());
    // A file that does not stay is none of the editor's business.
    let known = editor.writes().len();
    let body = "*** Add File: gone.rs\n+one\n*** Delete File: gone.rs\n";
    patch(&chat, body).await.unwrap();
    assert_eq!(editor.writes().len(), known);
}

#[tokio::test]
async fn new_file_that_the_editor_does_not_write() {
    let ws = Workspace::new().await;
    let file = ws.root.join("new.rs");
    let (chat, mut editor) = linked(&ws).await;
    editor.on_write(OnWrite::Refuse(-32603));
    let error = create(&chat, &file, "new\n").await.unwrap_err();
    assert!(error.contains("Zed refused to change"), "{error}");
    assert!(!file.exists());

    editor.on_write(OnWrite::Hang);
    let hangs = create(&chat, &file, "new\n");
    let error = editor.lets_time_out(hangs).await.unwrap_err();
    assert!(error.contains(UNKNOWN), "{error}");
    assert!(!file.exists(), "no empty file is left behind");
    editor.on_write(OnWrite::Save);
    let error = create(&chat, &file, "again\n").await.unwrap_err();
    assert!(error.contains(NOT_FINISHED), "{error}");
    // There is no file on which editor and disk could agree, only that there is none.
    time_passes(Duration::from_secs(60)).await;
    create(&chat, &file, "again\n").await.unwrap();
    assert_eq!(disk(&file), "again\n");

    let writes = editor.writes().len();
    for (name, refuse) in [("a.rs", "reads"), ("b.rs", "writes"), ("c.rs", "nothing")] {
        match refuse {
            "reads" => editor.refuses_reads(Some(-32603)),
            "writes" => editor.on_write(OnWrite::Refuse(-32601)),
            _ => {}
        }
        let file = ws.root.join(name);
        create(&chat, &file, "new\n").await.unwrap();
        assert_eq!(disk(&file), "new\n");
        editor.refuses_reads(None);
    }
    assert_eq!(
        editor.writes().len(),
        writes + 1,
        "the editor said that it cannot"
    );
}

#[tokio::test]
async fn new_file_stays_while_its_text_is_only_in_the_editor() {
    let ws = Workspace::new().await;
    let file = ws.root.join("new.rs");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::KeepUnsaved);
    let result = create(&chat, &file, "new\n").await.unwrap();
    assert!(result.contains(NOT_SAVED), "{result}");
    assert_eq!(disk(&file), "");
    let shown = chat.cat(&file).await;
    assert!(shown.contains("1 | new"), "{shown}");
    chat.edit(&file, "new", "newer").await.unwrap();
    editor.saves(&file);
    assert_eq!(disk(&file), "newer\n");
}

#[tokio::test]
async fn unsaved_result_is_reported_as_not_saved() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::KeepUnsaved);
    let result = chat.edit(&file, "one", "two").await.unwrap();
    assert!(result.contains("1 | two"), "{result}");
    assert!(result.contains(NOT_SAVED), "{result}");
    assert_eq!(disk(&file), "one\n");
    // The chat knows its own text, so it goes on without reading it again.
    chat.edit(&file, "two", "three").await.unwrap();
    assert_eq!(editor.shows(&file).unwrap(), "three\n");
    assert_eq!(disk(&file), "one\n");
}

#[tokio::test]
async fn timeout_after_dispatch_never_writes_disk_or_resends() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, mut editor) = linked(&ws).await;
    editor.on_write(OnWrite::Hang);
    let edit = chat.edit(&file, "one", "two");
    let error = editor.lets_time_out(edit).await.unwrap_err();
    assert!(error.contains(UNKNOWN), "{error}");
    assert_eq!(disk(&file), "one\n");
    let id = editor.writes()[0].id.clone();

    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(
        error.contains("has not seen what its last write left"),
        "{error}"
    );
    chat.cat(&file).await;
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(
        error.contains("has not finished an earlier write"),
        "{error}"
    );
    let other = Chat::new(&ws.gcx).await;
    let error = other.edit(&file, "one", "other").await.unwrap_err();
    assert!(
        error.contains("has not finished an earlier write"),
        "{error}"
    );
    assert_eq!(editor.writes().len(), 1);
    assert_eq!(disk(&file), "one\n");

    assert!(editor.answers_late(&id));
    editor.on_write(OnWrite::Save);
    chat.edit(&file, "one", "two").await.unwrap();
    assert_eq!(disk(&file), "two\n");
}

#[tokio::test]
async fn write_without_an_answer_blocks_its_file_until_editor_and_disk_agree() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, mut editor) = linked(&ws).await;
    let other = Chat::new(&ws.gcx).await;
    editor.on_write(OnWrite::Hang);
    let edit = chat.edit(&file, "one", "two");
    editor.lets_time_out(edit).await.unwrap_err();
    editor.on_write(OnWrite::Save);
    let refused = || async {
        for chat in [&chat, &other] {
            chat.cat(&file).await;
            let error = chat.edit(&file, "one", "1").await.unwrap_err();
            assert!(error.contains(NOT_FINISHED), "{error}");
        }
    };
    // The time-out took 15 s of the minute.
    time_passes(Duration::from_secs(30)).await;
    refused().await;
    editor.types(&file, "one\ntyped\n");
    time_passes(Duration::from_secs(20)).await;
    refused().await;

    editor.saves(&file);
    other.cat(&file).await;
    other.edit(&file, "one", "1").await.unwrap();
    chat.cat(&file).await;
    chat.edit(&file, "typed", "2").await.unwrap();
    assert_eq!(disk(&file), "1\n2\n");
}

#[tokio::test]
async fn lost_answer_is_a_success_when_the_text_is_there() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, mut editor) = linked(&ws).await;
    editor.on_write(OnWrite::SaveUnanswered);
    let edit = chat.edit(&file, "one", "two");
    let result = editor.lets_time_out(edit).await.unwrap();
    assert!(result.contains("1 | two"), "{result}");
    editor.on_write(OnWrite::Save);
    chat.edit(&file, "two", "three").await.unwrap();
    assert_eq!(editor.writes().len(), 2);
}

#[tokio::test]
async fn stopped_edit_needs_a_fresh_read() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, mut editor) = linked(&ws).await;
    editor.on_write(OnWrite::Hang);
    tokio::select! {
        _ = chat.edit(&file, "one", "two") => panic!("the editor does not answer"),
        _ = editor.receives_a_write() => {}
    }
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(
        error.contains("has not seen what its last write left"),
        "{error}"
    );
    let cancelled = editor.asked().into_iter().any(|asked| asked.op == "cancel");
    assert!(!cancelled, "a write cannot be taken back");
    assert_eq!(editor.writes().len(), 1);
}

#[tokio::test]
async fn lost_connection_leaves_the_file_to_the_editor_until_its_write_is_answered() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let clean = ws.file("b.rs", "one\n");
    let (chat, mut editor) = linked(&ws).await;
    let other = Chat::new(&ws.gcx).await;
    editor.on_write(OnWrite::Hang);
    let edit = chat.edit(&file, "one", "two");
    let disconnect = async {
        editor.receives_a_write().await;
        editor.disconnects().await;
    };
    let (result, ()) = tokio::join!(edit, disconnect);
    let error = result.unwrap_err();
    assert!(error.contains(UNKNOWN), "{error}");
    assert_eq!(disk(&file), "one\n");
    assert!(chat.edit(&file, "one", "two").await.is_err());
    chat.edit(&clean, "one", "two").await.unwrap();
    let shown = chat.cat(&file).await;
    assert!(shown.contains("1 | one"), "{shown}");
    let next = Editor::open(&ws.gcx, &chat.id, &ws.root);
    for refusal in [
        chat.edit(&file, "one", "newer").await,
        other.edit(&file, "one", "newer").await,
        rm(&chat, &file).await,
    ] {
        let error = refusal.unwrap_err();
        assert!(error.contains("has not finished"), "{error}");
    }
    assert_eq!(next.writes(), []);

    // The editor is done with formatting, and saves.
    command_writes(&file, "two\n");
    assert!(editor.answers_late(&editor.writes()[0].id));
    chat.cat(&file).await;
    chat.edit(&file, "two", "newer").await.unwrap();
    assert_eq!(disk(&file), "newer\n");
}

#[tokio::test]
async fn method_not_found_falls_back_only_when_buffer_matches_disk() {
    let ws = Workspace::new().await;
    let clean = ws.file("clean.rs", "one\n");
    let dirty = ws.file("dirty.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&dirty, "one\nunsaved\n");
    editor.on_write(OnWrite::Refuse(-32601));
    chat.cat(&dirty).await;
    let error = chat.edit(&dirty, "one", "two").await.unwrap_err();
    assert!(error.contains("has unsaved changes in Zed"), "{error}");
    assert_eq!(disk(&dirty), "one\n");
    let result = chat.edit(&clean, "one", "two").await.unwrap();
    assert!(!result.contains(NOT_SAVED), "{result}");
    assert_eq!(disk(&clean), "two\n");
    assert_eq!(editor.writes().len(), 1, "the editor said that it cannot");
}

#[tokio::test]
async fn editor_that_does_not_show_its_texts_is_not_used() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let reported = "one\nreported\n".to_string();
    crate::files_in_workspace::on_did_change(ws.gcx.clone(), &file, &reported).await;
    let (chat, editor) = linked(&ws).await;
    editor.refuses_reads(Some(-32601));
    chat.cat(&file).await;
    // From here on the chat is like one without a link.
    assert!(chat.cat(&file).await.contains("2 | reported"));
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(error.contains("unsaved editor changes"), "{error}");
    assert_eq!(editor.asked().len(), 1);
}

#[tokio::test]
async fn refusal_of_the_editor_is_not_circumvented_on_disk() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::Refuse(-32603));
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(error.contains("Zed refused to change"), "{error}");
    assert!(!error.contains("Ask the user to save"), "{error}");
    assert_eq!(disk(&file), "one\n");

    // Some editors let nobody write over unsaved text.
    editor.types(&file, "one\nunsaved\n");
    chat.cat(&file).await;
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(error.contains("Ask the user to save"), "{error}");
    assert_eq!(editor.shows(&file).unwrap(), "one\nunsaved\n");
    editor.saves(&file);
    editor.on_write(OnWrite::Save);
    chat.edit(&file, "one", "two").await.unwrap();
    assert_eq!(disk(&file), "two\nunsaved\n");
}

#[tokio::test]
async fn confirmation_without_effect_is_not_a_success() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::OnlyConfirm);
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(error.contains(UNKNOWN), "{error}");
    assert_eq!(disk(&file), "one\n");
}

#[tokio::test]
async fn editor_reformat_forces_reread() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::Format(|text| text.to_uppercase()));
    let result = chat.edit(&file, "one", "1a").await.unwrap();
    assert!(result.contains("1 | 1A\n2 | TWO"), "{result}");
    assert!(result.contains("Zed changed the text"), "{result}");
    let error = chat.edit(&file, "TWO", "2").await.unwrap_err();
    assert!(
        error.contains("has not seen what its last write left"),
        "{error}"
    );
    chat.cat(&file).await;
    chat.edit(&file, "TWO", "2B").await.unwrap();
    assert_eq!(disk(&file), "1A\n2B\n");
}

#[tokio::test]
async fn final_newline_from_the_editor_needs_no_reread() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::Format(|text| format!("{}\n", text.trim_end())));
    let result = chat.edit(&file, "one", "1").await.unwrap();
    assert!(result.contains("ended it with a newline"), "{result}");
    chat.edit(&file, "two", "2").await.unwrap();
    assert_eq!(disk(&file), "1\n2\n");
}

#[tokio::test]
async fn crlf_file_with_lf_editor_is_not_stale() {
    let ws = Workspace::new().await;
    let file = ws.file("a.txt", "one\r\ntwo\r\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    let result = chat.edit(&file, "one", "1").await.unwrap();
    assert!(!result.contains("⚠️"), "{result}");
    assert_eq!(editor.writes()[0].text, "1\ntwo\n");
    assert_eq!(disk(&file), "1\r\ntwo\r\n");
    editor.types(&file, "1\ntwo\nunsaved\n");
    chat.cat(&file).await;
    // Saving what the chat has read does not make its view stale.
    editor.saves(&file);
    chat.edit(&file, "two", "2").await.unwrap();
    assert_eq!(disk(&file), "1\r\n2\r\nunsaved\r\n");
}

#[tokio::test]
async fn byte_order_mark_survives() {
    let ws = Workspace::new().await;
    let file = ws.file("a.txt", "\u{feff}one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    chat.edit(&file, "two", "2").await.unwrap();
    assert_eq!(disk(&file), "\u{feff}one\n2\n");
    // Waits until the editor has loaded the file.
    chat.cat(&file).await;
    editor.types(&file, "one\n2\nunsaved\n");
    chat.cat(&file).await;
    let error = chat.edit(&file, "2", "3").await.unwrap_err();
    assert!(error.contains("byte order mark"), "{error}");
    assert_eq!(editor.writes(), []);
    assert_eq!(editor.shows(&file).unwrap(), "one\n2\nunsaved\n");
}

#[tokio::test]
async fn other_chat_cannot_overwrite_known_dirty_path() {
    let ws = Workspace::new().await;
    let file = ws.file("src/a.rs", "one\n");
    let clean = ws.file("src/b.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    let other = Chat::new(&ws.gcx).await;
    editor.on_write(OnWrite::KeepUnsaved);
    chat.edit(&file, "one", "two").await.unwrap();

    let refusals = [
        other.edit(&file, "one", "other").await,
        create(&other, &file, "other\n").await,
        patch(&other, "*** Update File: src/a.rs\n@@\n-one\n+other\n").await,
        rm(&other, &file).await,
        mv(&other, &file, &ws.root.join("c.rs")).await,
        mv(&other, &ws.root.join("src"), &ws.root.join("lib")).await,
        rm(&other, &ws.root.join("src")).await,
    ];
    for refusal in refusals {
        let error = refusal.unwrap_err();
        assert!(error.contains("not saved to disk"), "{error}");
        assert!(!error.contains("two"), "{error}");
    }
    assert_eq!(disk(&file), "one\n");
    other.edit(&clean, "one", "other").await.unwrap();

    editor.saves(&file);
    other.edit(&file, "two", "other").await.unwrap();
    assert_eq!(disk(&file), "other\n");
}

#[tokio::test]
async fn two_chats_of_one_editor_share_its_unsaved_text() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    let (second, same) = linked(&ws).await;
    let (third, different) = linked(&ws).await;
    for editor in [&editor, &same] {
        editor.types(&file, "one\nunsaved\n");
    }
    chat.cat(&file).await;
    second.cat(&file).await;
    let error = third.edit(&file, "one", "3").await.unwrap_err();
    assert!(error.contains("not saved to disk"), "{error}");
    assert_eq!(different.writes(), []);
    second.edit(&file, "one", "2").await.unwrap();
    assert_eq!(disk(&file), "2\nunsaved\n");
}

#[tokio::test]
async fn unsaved_files_are_not_deleted_or_moved() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "one\nunsaved\n");
    let refusals = [
        rm(&chat, &file).await,
        mv(&chat, &file, &ws.root.join("b.rs")).await,
        patch(&chat, "*** Delete File: a.rs\n").await,
        patch(
            &chat,
            "*** Update File: a.rs\n*** Move to: b.rs\n@@\n-one\n+two\n",
        )
        .await,
    ];
    for refusal in refusals {
        let error = refusal.unwrap_err();
        assert!(error.contains("unsaved editor changes"), "{error}");
    }
    assert_eq!(disk(&file), "one\n");
    editor.saves(&file);
    mv(&chat, &file, &ws.root.join("b.rs")).await.unwrap();
    rm(&chat, &ws.root.join("b.rs")).await.unwrap();
    assert_eq!(editor.writes(), []);
}

#[tokio::test]
async fn undo_restores_through_link() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::KeepUnsaved);
    editor.types(&file, "one\nunsaved\n");
    chat.cat(&file).await;
    chat.edit(&file, "one", "two").await.unwrap();
    let result = undo(&chat, &file).await.unwrap();
    assert!(result.contains("1 | one\n2 | unsaved"), "{result}");
    assert!(result.contains(NOT_SAVED), "{result}");
    assert_eq!(editor.shows(&file).unwrap(), "one\nunsaved\n");
    assert_eq!(disk(&file), "one\n");

    chat.edit(&file, "one", "two").await.unwrap();
    editor.types(&file, "two\nunsaved\nmore\n");
    chat.cat(&file).await;
    let error = undo(&chat, &file).await.unwrap_err();
    assert!(error.contains("changed since the recorded edit"), "{error}");
    assert_eq!(editor.shows(&file).unwrap(), "two\nunsaved\nmore\n");
}

#[tokio::test]
async fn undo_of_a_new_file_keeps_what_the_user_typed_into_it() {
    let ws = Workspace::new().await;
    let file = ws.root.join("new.rs");
    let (chat, editor) = linked(&ws).await;
    create(&chat, &file, "new\n").await.unwrap();
    editor.types(&file, "new\ntyped\n");
    chat.cat(&file).await;
    assert!(undo(&chat, &file).await.is_err());
    assert!(file.exists());
    editor.types(&file, "new\n");
    chat.cat(&file).await;
    undo(&chat, &file).await.unwrap();
    assert!(!file.exists());
}

#[tokio::test]
async fn create_race_has_one_winner() {
    let ws = Workspace::new().await;
    let file = ws.root.join("new.rs");
    let (first, first_editor) = linked(&ws).await;
    let (second, second_editor) = linked(&ws).await;
    let add = |chat: Chat, line: &'static str| async move {
        let body = format!("*** Add File: new.rs\n+{line}\n");
        patch(&chat, &body).await
    };
    let (one, two) = tokio::join!(add(first, "first"), add(second, "second"));
    assert_ne!(one.is_ok(), two.is_ok(), "{one:?} {two:?}");
    let winner = if one.is_ok() { "first\n" } else { "second\n" };
    assert_eq!(disk(&file), winner);
    assert_eq!(
        first_editor.writes().len() + second_editor.writes().len(),
        1
    );
}

#[tokio::test]
async fn apply_patch_reports_unknown_path() {
    let ws = Workspace::new().await;
    for name in ["a.rs", "b.rs", "c.rs"] {
        ws.file(name, "one\n");
    }
    ws.file("old.rs", "old\n");
    let (chat, mut editor) = linked(&ws).await;
    editor.on_write(OnWrite::Hang);
    let updates = ["a.rs", "b.rs"].map(update_one).concat();
    let body = format!("*** Delete File: old.rs\n{updates}");
    let patched = editor.lets_time_out(patch(&chat, &body)).await;
    let error = patched.unwrap_err();
    let at = |list: &str, name: &str| format!("{list}: [{}]", ws.root.join(name).display());
    assert!(error.contains(&at("Changed", "old.rs")), "{error}");
    assert!(error.contains(&at("Unknown", "a.rs")), "{error}");
    assert!(error.contains(&at("Unchanged", "b.rs")), "{error}");
    assert_eq!(editor.writes().len(), 1);

    let add = "*** Add File: new.rs\n+new\n";
    let error = editor.lets_time_out(patch(&chat, add)).await.unwrap_err();
    assert!(error.contains(&at("Unknown", "new.rs")), "{error}");

    editor.on_write(OnWrite::KeepUnsaved);
    let result = patch(&chat, &update_one("c.rs")).await.unwrap();
    assert!(result.contains(NOT_SAVED), "{result}");
    assert_eq!(disk(&ws.root.join("c.rs")), "one\n");
}

#[tokio::test]
async fn patch_stops_when_the_editor_changed_the_text_between_two_updates() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\ntwo\n");
    let (chat, editor) = linked(&ws).await;
    editor.on_write(OnWrite::Format(|text| text.to_uppercase()));
    let twice = "*** Update File: a.rs\n@@\n-one\n+1a\n*** Update File: a.rs\n@@\n-two\n+2b\n";
    let error = patch(&chat, twice).await.unwrap_err();
    assert!(error.contains("the editor changed the text"), "{error}");
    assert_eq!(disk(&file), "1A\nTWO\n");
    assert_eq!(editor.writes().len(), 1);
    chat.cat(&file).await;
    let result = patch(&chat, "*** Update File: a.rs\n@@\n-TWO\n+2b\n").await;
    let result = result.unwrap();
    assert!(result.contains("2 | 2B"), "{result}");
}

#[tokio::test]
async fn second_editor_with_its_own_text_blocks_the_write() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    let reported = |text: &str| {
        let (gcx, file, text) = (ws.gcx.clone(), file.clone(), text.to_string());
        async move { crate::files_in_workspace::on_did_change(gcx, &file, &text).await }
    };
    reported("one\nelsewhere\n").await;
    assert!(!chat.cat(&file).await.contains("elsewhere"));
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(error.contains("unsaved editor changes"), "{error}");
    let error = rm(&chat, &file).await.unwrap_err();
    assert!(error.contains("unsaved editor changes"), "{error}");
    // The same editor may also report its buffers.
    editor.types(&file, "one\nunsaved\n");
    reported("one\nunsaved\n").await;
    chat.cat(&file).await;
    chat.edit(&file, "one", "two").await.unwrap();
    assert_eq!(disk(&file), "two\nunsaved\n");
}

#[tokio::test]
async fn unreadable_editor_text_is_noted_by_cat_and_blocks_edits() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let large = ws.file("large.txt", format!("{}\n", "x".repeat(MAX_TEXT_BYTES)));
    let (chat, editor) = linked(&ws).await;
    editor.refuses_reads(Some(-32603));
    let shown = chat.cat(&file).await;
    assert!(shown.contains("1 | one"), "{shown}");
    assert!(shown.contains("may lack unsaved changes"), "{shown}");
    let refusals = [
        chat.edit(&file, "one", "two").await,
        rm(&chat, &file).await,
        create(&chat, &large, "small\n").await,
    ];
    for refusal in refusals {
        let error = refusal.unwrap_err();
        assert!(error.contains("could not be read from Zed"), "{error}");
    }
    assert_eq!(disk(&file), "one\n");
    // The editor does not know the file, so there is nothing unsaved in it.
    editor.refuses_reads(Some(-32002));
    chat.edit(&file, "one", "two").await.unwrap();
    assert_eq!(disk(&file), "two\n");
}

/// What is not text is left to the disk, whatever its size.
#[tokio::test]
async fn large_files_can_be_moved_and_deleted_unless_they_are_text() {
    let ws = Workspace::new().await;
    let (chat, editor) = linked(&ws).await;
    let target = ws.root.join("moved");
    let rest = vec![b'x'; MAX_TEXT_BYTES];
    for (name, beginning) in [
        ("video", &b"\0\0\0\x20ftypisom"[..]),
        ("latin-1", b"caf\xe9\n"),
    ] {
        let file = ws.file(name, [beginning, rest.as_slice()].concat());
        mv(&chat, &file, &target).await.unwrap();
        rm(&chat, &target).await.unwrap();
        assert!(!file.exists() && !target.exists());
    }
    assert_eq!(editor.asked(), []);

    // An "é" has two bytes, and one of them ends the part that is looked at.
    let text = ws.file("text", format!("x{}", "é".repeat(MAX_TEXT_BYTES / 2)));
    for refusal in [
        rm(&chat, &text).await,
        mv(&chat, &text, &target).await,
        create(&chat, &text, "small\n").await,
    ] {
        let error = refusal.unwrap_err();
        assert!(error.contains("larger than 4 MiB"), "{error}");
        assert!(error.contains("ask the user to save"), "{error}");
    }
    assert!(text.exists() && !target.exists());
}

#[tokio::test]
async fn empty_buffer_is_shown_as_empty() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "");
    let shown = chat.cat(&file).await;
    assert!(shown.contains("a.rs is empty."), "{shown}");
    // Only as what the disk has, not as the text of the file.
    assert_eq!(shown.matches("| one").count(), 1, "{shown}");
    create(&chat, &file, "two\n").await.unwrap();
    assert_eq!(disk(&file), "two\n");
}

#[tokio::test]
async fn outside_root_and_symlink_escape_use_no_link() {
    let ws = Workspace::new().await;
    let binary = ws.file("latin1.txt", b"caf\xe9\n");
    let sub = ws.file("sub/a.rs", "one\n");
    let sibling = ws.file("sub-other/a.rs", "one\n");
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &ws.root.join("sub"));
    chat.edit(&sibling, "one", "two").await.unwrap();
    assert_eq!(disk(&sibling), "two\n");
    #[cfg(unix)]
    {
        let outside = ws.outside("secret.txt", "one\n");
        let escape = ws.root.join("sub/escape.txt");
        std::os::unix::fs::symlink(&outside, &escape).unwrap();
        chat.cat(&escape).await;
        let _refused_or_on_disk = chat.edit(&escape, "one", "two").await;
    }
    assert_eq!(editor.asked(), []);
    chat.edit(&sub, "one", "two").await.unwrap();
    assert_eq!(editor.writes().len(), 1);

    let (chat, editor) = linked(&ws).await;
    let error = chat.edit(&binary, "caf", "tea").await.unwrap_err();
    assert!(!error.contains("Zed"), "{error}");
    assert_eq!(editor.asked(), []);
}

#[cfg(unix)]
#[tokio::test]
async fn editor_is_asked_by_the_names_it_uses() {
    let ws = Workspace::new().await;
    let file = ws.file("src/a.rs", "one\n");
    let alias = ws.outside("placeholder", "").with_file_name("alias");
    std::os::unix::fs::symlink(&ws.root, &alias).unwrap();
    let chat = Chat::new(&ws.gcx).await;
    let editor = Editor::open(&ws.gcx, &chat.id, &alias);
    chat.edit(&file, "one", "two").await.unwrap();
    assert_eq!(editor.writes()[0].path, alias.join("src/a.rs"));
    assert_eq!(disk(&file), "two\n");
}

#[tokio::test]
async fn privacy_blocked_path_is_never_requested() {
    let ws = Workspace::new().await;
    let file = ws.file("private/a.rs", "one\n");
    let policy = refact_privacy::PrivacyPolicy {
        blocked: vec!["*/private/*".into()],
        ..Default::default()
    };
    crate::privacy::save_privacy_policy(ws.gcx.clone(), policy)
        .await
        .unwrap();
    let (chat, editor) = linked(&ws).await;
    let shown = chat.cat(&file).await;
    assert!(!shown.contains("| one"), "{shown}");
    assert!(chat.edit(&file, "one", "two").await.is_err());
    assert!(create(&chat, &file, "two\n").await.is_err());
    assert!(
        patch(&chat, "*** Update File: private/a.rs\n@@\n-one\n+two\n")
            .await
            .is_err()
    );
    assert_eq!(editor.asked(), []);
    assert_eq!(disk(&file), "one\n");
}

#[tokio::test]
async fn other_chats_never_reach_the_editor() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    let child = Chat::new(&ws.gcx).await;
    // A child agent runs inside a tool call of its parent.
    let shown = chat
        .run(async {
            let shown = child.cat(&file).await;
            child.edit(&file, "one", "two").await.unwrap();
            shown
        })
        .await;
    assert!(shown.contains("1 | one"), "{shown}");
    assert_eq!(editor.asked(), []);
    assert_eq!(disk(&file), "two\n");
}

#[tokio::test]
async fn write_waits_for_the_lock_before_it_looks_at_the_editor() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    chat.cat(&file).await;
    let intent = crate::file_activity::WriteIntent::Contextual;
    let guard = crate::file_activity::begin_write(None, &file, intent, "test")
        .await
        .unwrap();
    let edit = chat.edit(&file, "one", "two");
    tokio::pin!(edit);
    while editor.asked().len() < 2 {
        assert!(futures::poll!(&mut edit).is_pending());
        tokio::task::yield_now().await;
    }
    std::fs::write(&file, "one\nfrom another writer\n").unwrap();
    drop(guard);
    let error = edit.await.unwrap_err();
    assert!(error.contains("changed since this chat"), "{error}");
    assert_eq!(editor.writes(), []);
    assert_eq!(disk(&file), "one\nfrom another writer\n");
}

#[tokio::test]
async fn unsaved_text_is_forgotten_with_the_link() {
    let ws = Workspace::new().await;
    let file = ws.file("a.rs", "one\n");
    let (chat, editor) = linked(&ws).await;
    editor.types(&file, "one\nunsaved\n");
    chat.cat(&file).await;
    assert!(refuse_known_unsaved(&file, false, None).await.is_err());
    editor.disconnects().await;
    refuse_known_unsaved(&file, false, None).await.unwrap();
    let error = chat.edit(&file, "one", "two").await.unwrap_err();
    assert!(
        error.contains("changed since this chat last read it"),
        "{error}"
    );
    assert!(chat.cat(&file).await.contains("1 | one"));
    chat.edit(&file, "one", "two").await.unwrap();
}
