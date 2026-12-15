use super::chats_risky::{hold_queue, install, other};
use super::*;

async fn automatic_change(app: &AppState, code: &str) -> Value {
    let m = run(app, code).await;
    assert_eq!(
        m.extra["python"]["calls"][0]["approval"], "not_needed",
        "{:?}",
        m.extra
    );
    result(&m)
}

fn turn_origin(at_ms: u64) -> refact_chat_history::history_gates::TurnOrigin {
    refact_chat_history::history_gates::TurnOrigin {
        automation: None,
        at_ms,
    }
}

#[tokio::test]
async fn keyed_regenerate_starts_one_answer_however_often_it_is_repeated() {
    let (_dir, app, _) = fixture().await;
    install(&app).await;
    let target = other(&app, "zone-key-rg", hold_queue).await;
    let code = "await engine('chats.regenerate', chat_id='zone-key-rg', request_id='start-1')";
    let first = automatic_change(&app, code).await;
    assert_eq!(first["ok"], true, "{first}");
    let request_id = first["data"]["request_id"].as_str().unwrap().to_string();
    assert!(request_id.starts_with("engine-key-"), "{request_id}");
    let again = result(&run(&app, code).await);
    assert_eq!(again["ok"], true, "{again}");
    assert_eq!(
        again["data"]["duplicate"], true,
        "the original receipt comes back: {again}"
    );
    assert_eq!(again["data"]["request_id"], request_id.as_str(), "{again}");
    {
        let s = target.lock().await;
        assert_eq!(
            s.command_queue.len(),
            1,
            "a repeated keyed start must not queue a second turn"
        );
        assert_eq!(s.command_queue[0].client_request_id, request_id);
    }
    crate::chat::trajectories::wait_live_writer_for_test(&app, &target).await;
    app.chat.sessions.write().await.remove("zone-key-rg");
    let reopened = result(&run(&app, code).await);
    assert_eq!(
        reopened["data"]["duplicate"], true,
        "the key outlives the live chat: {reopened}"
    );
    assert_eq!(
        reopened["data"]["request_id"],
        request_id.as_str(),
        "{reopened}"
    );
    assert!(
        app.chat.sessions.read().await.get("zone-key-rg").is_none(),
        "a duplicate start opens nothing"
    );
}

#[tokio::test]
async fn keyed_send_lands_once() {
    let (_dir, app, _) = fixture().await;
    install(&app).await;
    let target = other(&app, "zone-key-send", hold_queue).await;
    let code = "await engine('chats.send', chat_id='zone-key-send', text='do the thing', request_id='mail-1')";
    let first = automatic_change(&app, code).await;
    assert_eq!(first["ok"], true, "{first}");
    let again = automatic_change(&app, code).await;
    assert_eq!(again["data"]["outcome"], "duplicate", "{again}");
    assert_eq!(again["data"]["request_id"], first["data"]["request_id"]);
    let s = target.lock().await;
    let landed = s
        .messages
        .iter()
        .chain(
            s.pending_deliveries
                .iter()
                .flat_map(|delivery| delivery.messages.iter()),
        )
        .filter(|message| message.content.content_text_only() == "do the thing")
        .count();
    let queued = s
        .command_queue
        .iter()
        .filter(|request| {
            request.client_request_id == first["data"]["request_id"].as_str().unwrap()
        })
        .count();
    assert_eq!(landed + queued, 1, "the keyed send must land exactly once");
}

#[tokio::test]
async fn abort_with_a_run_pin_leaves_a_later_run_alone() {
    let (_dir, app, _) = fixture().await;
    install(&app).await;
    let target = other(&app, "zone-run-pin", |s| {
        hold_queue(s);
        s.runtime.state = refact_chat_api::SessionState::Generating;
        s.turn_origin = Some(turn_origin(222));
        s.turn_depth = 1;
        s.run_serial = 222;
        s.install_goal(
            "agent",
            "ship it",
            true,
            refact_chat_api::GoalBudget::default(),
        );
    })
    .await;
    let live = result(&run(&app, "await engine('chats.live')").await);
    let row = live["data"]["chats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "zone-run-pin")
        .cloned()
        .unwrap();
    assert_eq!(row["run"], 222, "{row}");
    let stale = automatic_change(
        &app,
        "await engine('chats.abort', chat_id='zone-run-pin', run=111)",
    )
    .await;
    assert_eq!(stale["data"]["aborted"], false, "{stale}");
    assert_eq!(stale["data"]["run"], 222, "{stale}");
    assert_eq!(
        target.lock().await.runtime.state,
        refact_chat_api::SessionState::Generating
    );
    // A replacement run keeps the latched turn origin but gets its own identity.
    target.lock().await.run_serial = 333;
    let replaced = automatic_change(
        &app,
        "await engine('chats.abort', chat_id='zone-run-pin', run=222)",
    )
    .await;
    assert_eq!(replaced["data"]["aborted"], false, "{replaced}");
    assert_eq!(replaced["data"]["run"], 333, "{replaced}");
    let current = automatic_change(
        &app,
        "await engine('chats.abort', chat_id='zone-run-pin', run=333)",
    )
    .await;
    assert_eq!(current["data"]["aborted"], true, "{current}");
    let s = target.lock().await;
    assert_eq!(
        s.goal_status,
        Some(refact_chat_api::GoalStatus::Active),
        "stopping a run does not stop goal pursuit"
    );
    assert!(!s.goal_stopped_by_abort);
}

#[tokio::test]
async fn aliases_name_chats_stably_and_resolve_to_the_same_chat() {
    let (dir, app, _) = fixture().await;
    install(&app).await;
    let root = project_root(&dir);
    let target = other(&app, "zone-alias", |s| {
        hold_queue(s);
        s.work_project_root = Some(root);
    })
    .await;
    let live = result(&run(&app, "await engine('chats.live')").await);
    let alias = live["data"]["chats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "zone-alias")
        .and_then(|row| row["alias"].as_str())
        .map(str::to_owned)
        .unwrap();
    assert!(crate::chat::alias::looks_like_alias(&alias), "{alias}");
    target.lock().await.thread.title = "renamed".into();
    let again = result(&run(&app, "await engine('chats.live')").await);
    assert!(again["data"]["chats"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == "zone-alias" && row["alias"] == alias.as_str()));
    let out = automatic_change(
        &app,
        &format!("await engine('chats.regenerate', chat_id='{alias}')"),
    )
    .await;
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["chat_id"], "zone-alias", "{out}");
    assert_eq!(target.lock().await.command_queue.len(), 1);
}

#[tokio::test]
async fn destructive_edits_keep_a_revision_that_restores_into_a_new_chat() {
    let (_dir, app, _) = fixture().await;
    install(&app).await;
    let target = other(&app, "zone-rev", hold_queue).await;
    let before = target.lock().await.messages.clone();
    let out = automatic_change(
        &app,
        "await engine('chats.remove_message', chat_id='zone-rev', message_id='zone-rev-m2')",
    )
    .await;
    assert_eq!(out["ok"], true, "{out}");
    let revision = out["data"]["revision"].as_str().unwrap().to_string();
    let listed = result(&run(&app, "await engine('chats.revisions', chat_id='zone-rev')").await);
    let rows = listed["data"]["revisions"].as_array().unwrap();
    assert_eq!(rows[0]["id"], revision.as_str(), "{listed}");
    assert_eq!(rows[0]["operation"], "chats.remove_message");
    assert_eq!(rows[0]["messages"], before.len());
    let restored = automatic_change(
        &app,
        &format!(
            "await engine('chats.restore_revision', chat_id='zone-rev', revision='{revision}')"
        ),
    )
    .await;
    assert_eq!(restored["ok"], true, "{restored}");
    let new_id = restored["data"]["chat_id"].as_str().unwrap().to_string();
    assert_ne!(new_id, "zone-rev");
    let copy = app
        .chat
        .sessions
        .read()
        .await
        .get(&new_id)
        .cloned()
        .unwrap();
    let copy = copy.lock().await;
    assert_eq!(
        copy.messages
            .iter()
            .map(|m| m.content.content_text_only())
            .collect::<Vec<_>>(),
        before
            .iter()
            .map(|m| m.content.content_text_only())
            .collect::<Vec<_>>(),
    );
    assert!(
        !copy.thread.auto_approve_editing_tools && !copy.thread.auto_approve_dangerous_commands
    );
    drop(copy);
    let saved = target.lock().await.saved_path_for_test().unwrap();
    assert!(!crate::chat::history_revisions::list(&saved)
        .await
        .is_empty());
    crate::chat::trajectories::delete_trajectory(&app, "zone-rev")
        .await
        .unwrap();
    assert!(
        crate::chat::history_revisions::list(&saved)
            .await
            .is_empty(),
        "a deleted chat keeps no history revisions"
    );
    assert!(!saved.with_extension("revisions").exists());
}

fn project_root(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dunce::simplified(&std::fs::canonicalize(dir.path().join("project")).unwrap()).to_path_buf()
}

async fn admitted_peer(
    app: &AppState,
    dir: &tempfile::TempDir,
    chat_id: &str,
) -> Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>> {
    other(app, chat_id, |session| {
        session.work_project_root = Some(project_root(dir));
        hold_queue(session);
    })
    .await
}

fn mail_events(s: &crate::chat::types::ChatSession) -> Vec<crate::call_validation::ChatMessage> {
    s.messages
        .iter()
        .chain(
            s.pending_deliveries
                .iter()
                .flat_map(|delivery| delivery.messages.iter()),
        )
        .filter(|message| {
            message
                .extra
                .get("event")
                .is_some_and(|event| event["source"] == "chat.mail")
        })
        .cloned()
        .collect()
}

async fn run_in(app: &AppState, chat: &str, code: &str) -> crate::call_validation::ChatMessage {
    let ccx = Arc::new(tokio::sync::Mutex::new(
        crate::at_commands::at_commands::AtCommandsContext::new_from_app(
            app.clone(),
            16384,
            20,
            false,
            vec![],
            chat.into(),
            None,
            "model".into(),
            None,
            None,
        )
        .await,
    ));
    run_ccx(ccx, code).await
}

#[tokio::test]
async fn mail_lands_as_mail_and_requests_close_through_replies() {
    let (dir, app, _) = fixture().await;
    install(&app).await;
    let peer = admitted_peer(&app, &dir, "zone-mail").await;
    let note_run = run(
        &app,
        "await engine('chats.mail', chat_id='zone-mail', text='fyi')",
    )
    .await;
    assert_eq!(
        note_run.extra["python"]["calls"][0]["approval"],
        "not_needed"
    );
    let note = result(&note_run);
    assert_eq!(note["ok"], true, "{note}");
    let receipt = &note_run.extra["delivery_receipt"];
    assert_eq!(&note["data"]["delivery_receipt"], receipt);
    assert_eq!(receipt["text"], "fyi");
    assert_eq!(receipt["mail_kind"], "note");
    assert_eq!(
        receipt["call_id"],
        note_run.extra["python"]["calls"][0]["call_id"]
    );
    assert_eq!(receipt["route"]["kind"], "chat_mail");
    assert_eq!(receipt["route"]["from"]["chat_id"], "python-test");
    assert_eq!(receipt["route"]["to"]["chat_id"], "zone-mail");
    assert_eq!(receipt["route"]["to"], receipt["to"]);
    {
        let s = peer.lock().await;
        let landed = mail_events(&s);
        assert_eq!(landed.len(), 1);
        let stamped = s
            .messages
            .iter()
            .cloned()
            .chain(s.pending_deliveries.iter().flat_map(|d| d.stamp_messages()))
            .find(|m| m.extra.get("route").is_some())
            .unwrap();
        assert_eq!(stamped.extra["route"], receipt["route"]);
        assert_eq!(stamped.extra["delivery"]["id"], receipt["delivery_id"]);
        assert_eq!(
            landed[0].role, "event",
            "mail never reads as a user message"
        );
        assert!(landed[0]
            .content
            .content_text_only()
            .starts_with("[note from "));
        assert!(
            !s.pending_deliveries.iter().any(|delivery| delivery.wake),
            "a note starts no turn"
        );
    }
    let request_run = run(
        &app,
        "await engine('chats.mail', chat_id='zone-mail', text='please review', kind='request')",
    )
    .await;
    assert_eq!(
        request_run.extra["python"]["calls"][0]["approval"],
        "not_needed"
    );
    let request = result(&request_run);
    let id = request["data"]["request_id"].as_str().unwrap().to_string();
    let pending = result(
        &run(
            &app,
            &format!("await engine('chats.wait', any_of=[{{'reply': '{id}'}}], timeout_secs=0)"),
        )
        .await,
    );
    assert_eq!(pending["data"]["satisfied"], false, "{pending}");
    assert_eq!(pending["data"]["timed_out"], true, "{pending}");
    assert_eq!(
        super::chats_risky::refused(
            &app,
            &format!("await engine('chats.reply', request_id='{id}', text='self')")
        )
        .await,
        "TypeError",
        "only the recipient answers"
    );
    {
        let mut target = peer.lock().await;
        let request =
            crate::chat::test_command_request("delivery-wake-test", json!({"type":"regenerate"}));
        if let Some(delivery) = target
            .pending_deliveries
            .iter()
            .find(|delivery| delivery.wake)
        {
            let stamped = crate::chat::delivery::delivery_tail(delivery);
            target.messages.extend(stamped);
        }
        crate::chat::queue::latch_turn_origin(&mut target, &request);
        assert_eq!(
            target.turn_origin.as_ref().unwrap().automation.as_deref(),
            Some("a delivery from chat.mail")
        );
    }
    let reply = run_in(
        &app,
        "zone-mail",
        &format!("await engine('chats.reply', request_id='{id}', text='looks good')"),
    )
    .await;
    assert_eq!(reply.extra["python"]["calls"][0]["approval"], "not_needed");
    assert_eq!(result(&reply)["data"]["status"], "replied");
    let response = &reply.extra["delivery_receipt"];
    assert_eq!(response["route"]["question_id"], id);
    assert_eq!(response["route"]["from"], receipt["to"]);
    assert_eq!(response["to"], receipt["route"]["from"]);
    assert_eq!(response["text"], "looks good");
    let done = result(
        &run(&app, &format!("await engine('chats.wait', any_of=[{{'reply': '{id}'}}], all_of=[{{'at_ms': 0}}], timeout_secs=5)")).await,
    );
    assert_eq!(done["data"]["satisfied"], true, "{done}");
    let listed = result(&run(&app, "await engine('chats.requests')").await);
    let row = listed["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id.as_str())
        .cloned()
        .unwrap();
    assert_eq!(row["status"], "replied");
    assert_eq!(row["direction"], "outgoing");
    assert_eq!(row["reply"], "looks good");
}

#[tokio::test]
async fn mail_receipts_are_correlated_to_real_calls_not_python_output() {
    let (dir, app, _) = fixture().await;
    install(&app).await;
    let _peer = admitted_peer(&app, &dir, "zone-many").await;
    let fake = "{'delivery_receipt': {'to': {'chat_id': 'fake'}}}";
    let forged = run(&app, fake).await;
    assert_eq!(result(&forged)["delivery_receipt"]["to"]["chat_id"], "fake");
    assert!(!forged.extra.contains_key("delivery_receipt"));
    let multiple = run(&app, &format!(
        "await engine('chats.mail', chat_id='zone-many', text='first')\nawait engine('chats.mail', chat_id='zone-many', text='second')\n{fake}"
    )).await;
    assert!(!multiple.extra.contains_key("delivery_receipt"));
    let receipts = multiple.extra["delivery_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for (index, text) in ["first", "second"].into_iter().enumerate() {
        let call = &multiple.extra["python"]["calls"][index];
        assert_eq!(receipts[index]["call_id"], call["call_id"]);
        assert_eq!(receipts[index]["seq"], call["seq"]);
        assert_eq!(receipts[index]["text"], text);
        assert_eq!(receipts[index]["to"]["chat_id"], "zone-many");
    }
    assert_ne!(receipts[0]["delivery_id"], receipts[1]["delivery_id"]);
}

#[tokio::test]
async fn assignments_to_this_chat_are_accepted_and_finished_with_notes() {
    let (dir, app, _) = fixture().await;
    install(&app).await;
    let sender = other(&app, "zone-assigner", hold_queue).await;
    let record = crate::chat::mail::create(
        &project_root(&dir),
        crate::chat::mail::MailKind::Assignment,
        "zone-assigner",
        "python-test",
        "migrate the callers",
        None,
    )
    .await
    .unwrap();
    let accepted = automatic_change(
        &app,
        &format!(
            "await engine('chats.reply', request_id='{}', text='on it', outcome='accepted')",
            record.id
        ),
    )
    .await;
    assert_eq!(accepted["data"]["status"], "accepted", "{accepted}");
    let done = automatic_change(
        &app,
        &format!(
            "await engine('chats.reply', request_id='{}', text='finished')",
            record.id
        ),
    )
    .await;
    assert_eq!(done["data"]["status"], "done", "{done}");
    {
        let s = sender.lock().await;
        assert_eq!(mail_events(&s).len(), 2);
        assert!(
            !s.pending_deliveries.iter().any(|delivery| delivery.wake),
            "answers start no turn"
        );
    }
    assert_eq!(
        super::chats_risky::refused(
            &app,
            &format!(
                "await engine('chats.reply', request_id='{}', text='again')",
                record.id
            )
        )
        .await,
        "TypeError"
    );
}

#[tokio::test]
async fn another_chats_artifacts_are_listed_read_and_imported_by_link() {
    let (dir, app, _) = fixture().await;
    install(&app).await;
    admitted_peer(&app, &dir, "zone-art").await;
    let written = run_in(
        &app,
        "zone-art",
        "open(ARTIFACTS_DIR + '/report.txt', 'w').write('hello from zone-art')",
    )
    .await;
    assert!(
        written.extra["python"]["error"].is_null(),
        "{:?}",
        written.extra
    );
    let listed = result(&run(&app, "await engine('chats.artifacts', chat_id='zone-art')").await);
    let link = listed["data"]["artifacts"][0]["link"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(link, "refact://artifact/zone-art/report.txt", "{listed}");
    let read = result(
        &run(
            &app,
            &format!("await engine('chats.read_artifact', link='{link}')"),
        )
        .await,
    );
    assert_eq!(read["data"]["text"], "hello from zone-art", "{read}");
    let imported = automatic_change(
        &app,
        &format!("await engine('chats.import_artifact', link='{link}', to='copies/report.txt')"),
    )
    .await;
    assert_eq!(
        imported["data"]["link"], "refact://artifact/python-test/copies/report.txt",
        "{imported}"
    );
    assert_eq!(imported["data"]["sha256"], read["data"]["sha256"]);
    let traversal = run(
        &app,
        "await engine('chats.read_artifact', link='refact://artifact/zone-art/../secret')",
    )
    .await;
    assert_eq!(
        traversal.extra["python"]["error"]["type"], "TypeError",
        "{:?}",
        traversal.extra
    );
}

#[tokio::test]
async fn another_chats_artifact_listing_omits_names_its_reads_would_refuse() {
    let (dir, app, _) = fixture().await;
    install(&app).await;
    admitted_peer(&app, &dir, "zone-hidden").await;
    let written = run_in(
        &app,
        "zone-hidden",
        "open(ARTIFACTS_DIR + '/report.txt', 'w').write('shown')\n\
         open(ARTIFACTS_DIR + '/withheld-report.txt', 'w').write('hidden')",
    )
    .await;
    assert!(
        written.extra["python"]["error"].is_null(),
        "{:?}",
        written.extra
    );
    crate::privacy::save_privacy_policy(
        app.gcx.clone(),
        refact_privacy::PrivacyPolicy {
            blocked: vec!["withheld-report.txt".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let listed = result(
        &run(
            &app,
            "await engine('chats.artifacts', chat_id='zone-hidden')",
        )
        .await,
    );
    let paths = listed["data"]["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["path"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["report.txt"], "{listed}");
}

#[tokio::test]
async fn another_chats_artifact_listing_reports_unavailable_privacy_rules() {
    let (dir, app, _) = fixture().await;
    install(&app).await;
    admitted_peer(&app, &dir, "zone-unknown").await;
    let written = run_in(
        &app,
        "zone-unknown",
        "open(ARTIFACTS_DIR + '/report.txt', 'w').write('kept')",
    )
    .await;
    assert!(
        written.extra["python"]["error"].is_null(),
        "{:?}",
        written.extra
    );
    let root = crate::files_correction::get_active_project_path(app.gcx.clone())
        .await
        .unwrap();
    let pause = crate::python_tool::workspace::arm_pause(&root, "after_run_privacy");
    let (listed, ()) = tokio::join!(
        run(
            &app,
            "await engine('chats.artifacts', chat_id='zone-unknown')"
        ),
        async {
            pause.reached().await;
            let global = app.gcx.config_dir.join("privacy.yaml");
            tokio::fs::write(global, "privacy_rules: [").await.unwrap();
            crate::privacy::reload_privacy(app.gcx.clone())
                .await
                .unwrap();
            pause.release();
        }
    );
    let call = &listed.extra["python"]["calls"][0];
    assert_eq!(
        call["status"], "failed",
        "an unavailable policy listed as empty: {call}"
    );
    assert!(call["summary"]
        .as_str()
        .is_some_and(|summary| summary.contains("could not be loaded")));
}

#[test]
fn a_truncated_artifact_folder_keeps_the_first_names_whatever_the_read_order() {
    use super::super::chats::FirstByName;
    let first = |names: &[&'static str], cap| {
        let mut first = FirstByName::new(cap);
        for name in names {
            first.push(*name, *name);
        }
        first.finish()
    };
    assert_eq!(first(&["c", "a", "d", "b"], 2), (vec!["a", "b"], true));
    assert_eq!(first(&["d", "b", "c", "a"], 2), (vec!["a", "b"], true));
    assert_eq!(first(&["b", "a"], 2), (vec!["a", "b"], false));
}

#[tokio::test]
async fn work_mail_follows_the_chat_that_directs_the_work_now() {
    use crate::chat::mail::{MailKind, MailStatus, WorkSide};
    let (dir, app, _) = fixture().await;
    install(&app).await;
    let root = project_root(&dir);
    let work = "goal:zone-parent:base-1";
    let key = refact_work_core::WorkKey::goal("zone-parent:base-1");
    let _worker = other(&app, "zone-worker", hold_queue).await;
    let _outsider = admitted_peer(&app, &dir, "zone-outsider").await;
    // The departed parent sent an assignment for its work, and the worker asked the work a question.
    let assignment = crate::chat::mail::create(
        &root,
        MailKind::Assignment,
        "zone-parent",
        "zone-worker",
        "migrate the callers",
        Some((work, WorkSide::Sender)),
    )
    .await
    .unwrap();
    let question = crate::chat::mail::create(
        &root,
        MailKind::Request,
        "zone-worker",
        "zone-parent",
        "which API version?",
        Some((work, WorkSide::Recipient)),
    )
    .await
    .unwrap();
    let private = crate::chat::mail::create(
        &root,
        MailKind::Request,
        "zone-worker",
        "zone-parent",
        "a private aside",
        None,
    )
    .await
    .unwrap();
    // Before anyone takes the work over, this chat sees none of it.
    let before = result(&run(&app, "await engine('chats.requests')").await);
    assert!(
        before["data"]["requests"].as_array().unwrap().is_empty(),
        "{before}"
    );
    // This chat takes the work over.
    let (store, access) = crate::chat::goal_retention::open_store(&root)
        .await
        .unwrap();
    let record = store
        .import_goal_work(&access, &key, "python-test", json!({"status": "active"}))
        .await
        .unwrap();
    store.close().await.unwrap();
    session(&app)
        .await
        .lock()
        .await
        .set_project_goal_custody_for_test(Some(refact_work_core::store::goals::GoalWorkCustody {
            key: key.clone(),
            origin_chat_id: record.origin_chat_id.clone(),
            controller_chat_id: record.controller_chat_id.clone(),
            revision: record.revision,
        }));
    let listed = result(&run(&app, "await engine('chats.requests', open_only=True)").await);
    let rows = listed["data"]["requests"].as_array().unwrap();
    let row = |id: &str| rows.iter().find(|row| row["id"] == id).cloned();
    let asked = row(&question.id).unwrap();
    assert_eq!(asked["direction"], "incoming", "{asked}");
    assert_eq!(asked["via_work"], true, "{asked}");
    assert_eq!(row(&assignment.id).unwrap()["direction"], "outgoing");
    assert!(
        row(&private.id).is_none(),
        "mail to the departed chat alone is not forwarded"
    );
    let outside = result(&run_in(&app, "zone-outsider", "await engine('chats.requests')").await);
    assert!(
        outside["data"]["requests"].as_array().unwrap().is_empty(),
        "a chat that does not direct the work sees none of its mail: {outside}"
    );
    let answered = automatic_change(
        &app,
        &format!(
            "await engine('chats.reply', request_id='{}', text='use v2')",
            question.id
        ),
    )
    .await;
    assert_eq!(answered["data"]["status"], "replied", "{answered}");
    assert_eq!(
        answered["data"]["delivered_to"], "zone-worker",
        "{answered}"
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            &format!(
                "await engine('chats.reply', request_id='{}', text='x')",
                private.id
            ),
        )
        .await,
        "TypeError",
        "private mail to the departed chat stays unanswerable by its successor"
    );
    let withdrawn = automatic_change(
        &app,
        &format!(
            "await engine('chats.withdraw', request_id='{}')",
            assignment.id
        ),
    )
    .await;
    assert_eq!(withdrawn["data"]["status"], "withdrawn", "{withdrawn}");
    assert_eq!(
        crate::chat::mail::get(&root, &assignment.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MailStatus::Withdrawn
    );
    // New mail for the work records which side the work is on, and answers to it reach
    // whichever chat directs the work.
    let sent = automatic_change(
        &app,
        &format!("await engine('chats.mail', chat_id='zone-worker', kind='request', text='status?', work='{work}')"),
    )
    .await;
    let sent_id = sent["data"]["request_id"].as_str().unwrap().to_string();
    let sent = crate::chat::mail::get(&root, &sent_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sent.from_work.as_deref(), Some(work));
    assert_eq!(
        crate::chat::goal_retention::work_controller(&root, work)
            .await
            .unwrap()
            .as_deref(),
        Some("python-test")
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.mail', chat_id='zone-worker', kind='request', text='x', work='goal:someone:else')",
        )
        .await,
        "PermissionError",
        "mail can name work only when one of the two chats directs it"
    );
}

#[tokio::test]
async fn a_former_controller_no_longer_acts_for_its_work_mail() {
    use crate::chat::mail::{MailKind, WorkSide};
    let (dir, app, _) = fixture().await;
    install(&app).await;
    let root = project_root(&dir);
    let work = "goal:zone-handed:base-1";
    let key = refact_work_core::WorkKey::goal("zone-handed:base-1");
    let _worker = other(&app, "zone-hw-worker", hold_queue).await;
    let _successor = other(&app, "zone-hw-next", hold_queue).await;
    // While this chat directed the work it assigned a task for it and was asked about it.
    let assignment = crate::chat::mail::create(
        &root,
        MailKind::Assignment,
        "python-test",
        "zone-hw-worker",
        "migrate the callers",
        Some((work, WorkSide::Sender)),
    )
    .await
    .unwrap();
    let question = crate::chat::mail::create(
        &root,
        MailKind::Request,
        "zone-hw-worker",
        "python-test",
        "which API version?",
        Some((work, WorkSide::Recipient)),
    )
    .await
    .unwrap();
    let aside = crate::chat::mail::create(
        &root,
        MailKind::Request,
        "zone-hw-worker",
        "python-test",
        "an aside",
        None,
    )
    .await
    .unwrap();
    // Another chat directs the work now, though this chat still holds its old copy of custody.
    let (store, access) = crate::chat::goal_retention::open_store(&root)
        .await
        .unwrap();
    let record = store
        .import_goal_work(&access, &key, "zone-hw-next", json!({"status": "active"}))
        .await
        .unwrap();
    store.close().await.unwrap();
    session(&app)
        .await
        .lock()
        .await
        .set_project_goal_custody_for_test(Some(refact_work_core::store::goals::GoalWorkCustody {
            key: key.clone(),
            origin_chat_id: record.origin_chat_id.clone(),
            controller_chat_id: Some("python-test".into()),
            revision: record.revision,
        }));
    for code in [
        format!(
            "await engine('chats.reply', request_id='{}', text='use v2')",
            question.id
        ),
        format!(
            "await engine('chats.withdraw', request_id='{}')",
            assignment.id
        ),
    ] {
        assert_eq!(
            super::chats_risky::refused(&app, &code).await,
            "TypeError",
            "the store, not the stale copy, decides who acts for the work: {code}"
        );
    }
    let answered = automatic_change(
        &app,
        &format!(
            "await engine('chats.reply', request_id='{}', text='noted')",
            aside.id
        ),
    )
    .await;
    assert_eq!(
        answered["data"]["delivered_to"], "zone-hw-worker",
        "mail between chats stays theirs: {answered}"
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.mail', chat_id='zone-hw-worker', kind='request', text='x', work='goal:python-test:made-up')",
        )
        .await,
        "PermissionError",
        "a work ID that merely names this chat is not work it directs"
    );
    let listed = result(&run(&app, "await engine('chats.requests')").await);
    let asked = listed["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == question.id.as_str())
        .cloned()
        .unwrap();
    assert_eq!(
        asked["direction"], "not_directed_here",
        "work mail this chat no longer answers: {asked}"
    );
}

#[tokio::test]
async fn branch_installs_distinct_paused_work_and_transfer_needs_durable_directed_work() {
    let (_dir, app, _) = fixture().await;
    install(&app).await;
    session(&app).await.lock().await.install_goal(
        "agent",
        "zone migrate the callers",
        true,
        refact_chat_api::GoalBudget::default(),
    );
    let target = other(&app, "zone-branch", hold_queue).await;
    let branched = automatic_change(
        &app,
        "await engine('chats.goal_control', chat_id='zone-branch', action='branch')",
    )
    .await;
    assert_eq!(branched["ok"], true, "{branched}");
    let from_work = branched["data"]["branch"]["from_work"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(from_work.starts_with("goal:python-test:"), "{branched}");
    {
        let t = target.lock().await;
        let queued: Vec<Value> = t
            .command_queue
            .iter()
            .map(|request| serde_json::to_value(&request.command).unwrap())
            .collect();
        assert_eq!(queued.len(), 2, "{queued:?}");
        assert_eq!(queued[0]["type"], "set_goal");
        assert_eq!(queued[0]["content"], "zone migrate the callers");
        assert_eq!(queued[1]["type"], "goal_control");
        assert_eq!(
            queued[1]["action"], "pause",
            "branched work waits to be started"
        );
        assert_eq!(
            mail_events(&t).len(),
            1,
            "the branch is announced as trusted mail"
        );
    }
    {
        let me = session(&app).await;
        let me = me.lock().await;
        let goal = me.goal.as_ref().unwrap();
        assert_eq!(
            goal.content, "zone migrate the callers",
            "the source goal is unchanged"
        );
        assert!(goal
            .events
            .iter()
            .any(|event| event.kind == "work_branched"));
    }
    let running = target.lock().await.queue_processor_running.clone();
    let worker = tokio::spawn(crate::chat::process_command_queue(
        app.clone(),
        target.clone(),
        running,
    ));
    super::chats_risky::until(&target, |s| {
        s.command_queue.is_empty()
            && s.goal
                .as_ref()
                .is_some_and(|goal| goal.status == refact_chat_api::GoalStatus::Paused)
    })
    .await;
    worker.abort();
    assert_eq!(
        target.lock().await.goal.as_ref().unwrap().content,
        "zone migrate the callers",
        "the branched copy is installed and held paused"
    );
    let _busy = other(&app, "zone-has-goal", |s| {
        hold_queue(s);
        s.install_goal(
            "agent",
            "its own work",
            true,
            refact_chat_api::GoalBudget::default(),
        );
    })
    .await;
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.goal_control', chat_id='zone-has-goal', action='branch')"
        )
        .await,
        "TypeError",
        "a chat that has a goal is not branched into"
    );
    let custodian = other(&app, "zone-custodian", hold_queue).await;
    custodian
        .lock()
        .await
        .set_project_goal_custody_for_test(Some(refact_work_core::store::goals::GoalWorkCustody {
            key: refact_work_core::WorkKey::goal("zone-elsewhere:base"),
            origin_chat_id: "zone-elsewhere".into(),
            controller_chat_id: Some("zone-custodian".into()),
            revision: refact_work_core::store::goals::GoalWorkRevision {
                custody: 1,
                state: 1,
            },
        }));
    let refused_branch = result(
        &run(
            &app,
            "try:\n    r = await engine('chats.goal_control', chat_id='zone-custodian', action='branch')\n    out = [r['ok'], r.get('error')]\nexcept Exception as e:\n    out = [False, type(e).__name__ + ': ' + str(e)]\nout",
        )
        .await,
    );
    assert_eq!(refused_branch[0], false, "{refused_branch}");
    assert!(
        custodian.lock().await.command_queue.is_empty(),
        "a chat holding adopted work is not given a competing goal"
    );
    let _receiver = other(&app, "zone-receiver", hold_queue).await;
    assert_eq!(
        super::chats_risky::refused(
            &app,
            &format!("await engine('chats.goal_control', chat_id='zone-receiver', action='transfer', work_id='{from_work}', custody_revision=1, state_revision=1)"),
        )
        .await,
        "TypeError",
        "this chat's own goal is branched, not transferred"
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.goal_control', chat_id='zone-receiver', action='transfer', work_id='goal:someone:else', custody_revision=1, state_revision=1)",
        )
        .await,
        "PermissionError",
        "only the chat directing work hands it over"
    );
}

#[tokio::test]
async fn a_controller_hands_its_durable_work_to_another_chat_through_goal_control() {
    use crate::chat::goal_retention;
    use refact_chat_api::GoalStatus;
    let (_dir, app, _) = fixture().await;
    install(&app).await;
    // A departed chat's goal was kept as project work.
    let _departed = other(&app, "zone-departed", |s| {
        s.install_goal(
            "agent",
            "zone migrate the callers",
            true,
            refact_chat_api::GoalBudget::default(),
        );
    })
    .await;
    let (root, key) = goal_retention::retain_saved_goal_for_test(&app, "zone-departed").await;
    let work = format!("goal:{}", key.id);
    let stored = || async {
        goal_retention::read_work(&root, &work)
            .await
            .unwrap()
            .unwrap()
    };
    // This chat adopts it and resumes it, so it pursues the work as a live attempt.
    let me = session(&app).await;
    {
        let mut s = me.lock().await;
        s.thread.model = "model".into();
        s.work_project_root = Some(root.clone());
    }
    super::chats_risky::save(&app, &*me.lock().await).await;
    crate::chat::trajectories::bind_saved_live_writer_for_test(&app, &me).await;
    goal_retention::adopt_for_saved_receiver(&app, &me, &root, None, &key, stored().await.revision)
        .await
        .unwrap();
    goal_retention::resume_saved_receiver_goal(&app, &me, &root, None)
        .await
        .unwrap();
    assert!(me.lock().await.project_goal_run.is_some());
    let receiver_root = root.clone();
    let receiver = other(&app, "zone-receiver", |s| {
        hold_queue(s);
        s.thread.root_chat_id = None;
        s.work_project_root = Some(receiver_root);
    })
    .await;
    let transfer = |revision: refact_work_core::store::goals::GoalWorkRevision| {
        format!(
            "try:\n    r = await engine('chats.goal_control', chat_id='zone-receiver', action='transfer', work_id='{work}', custody_revision={}, state_revision={})\n    out = [r['ok'], r.get('error')]\nexcept Exception as e:\n    out = [False, type(e).__name__ + ': ' + str(e)]\nout",
            revision.custody, revision.state
        )
    };

    // Handing it over under its own live attempt would revoke that attempt mid-call: refused
    // before any card.
    let revision = stored().await.revision;
    let refused = run(
        &app,
        &format!(
            "await engine('chats.goal_control', chat_id='zone-receiver', action='transfer', work_id='{work}', custody_revision={}, state_revision={})",
            revision.custody, revision.state
        ),
    )
    .await;
    let error = &refused.extra["python"]["error"];
    assert_eq!(error["type"], "TypeError", "{error}");
    let shown = format!("{error} {}", refused.content.content_text_only());
    assert!(shown.contains("live attempt"), "{shown}");
    assert!(
        session(&app)
            .await
            .lock()
            .await
            .runtime
            .python_approvals
            .is_empty(),
        "no card was raised"
    );
    assert_eq!(
        stored().await.controller_chat_id.as_deref(),
        Some("python-test"),
        "nothing moved"
    );

    // Once the attempt has ended, the hand-over moves the work and releases this chat at once.
    me.lock()
        .await
        .goal_set_status_reason(GoalStatus::Paused, "handing_over");
    goal_retention::settle_finished_adopted_run(&me).await;
    assert!(me.lock().await.project_goal_run.is_none());
    let moved = automatic_change(&app, &transfer(stored().await.revision)).await;
    assert_eq!(moved[0], true, "{moved}");
    assert_eq!(
        stored().await.controller_chat_id.as_deref(),
        Some("zone-receiver")
    );
    {
        let s = me.lock().await;
        assert!(
            s.project_goal_custody_for_test().is_none(),
            "this chat no longer directs the work"
        );
        let goal = s.goal.as_ref().unwrap();
        assert!(!goal.active);
        assert_eq!(goal.status, GoalStatus::Transferred);
        assert_eq!(goal.transferred_to.as_deref(), Some("zone-receiver"));
    }
    {
        let r = receiver.lock().await;
        let custody = r
            .project_goal_custody_for_test()
            .expect("the receiver holds custody");
        assert_eq!(custody.controller_chat_id.as_deref(), Some("zone-receiver"));
        assert!(
            r.project_goal_run.is_none(),
            "nothing runs until the receiver resumes it"
        );
    }
    let _fresh = other(&app, "zone-fresh", hold_queue).await;
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.goal_control', chat_id='zone-fresh', action='branch')"
        )
        .await,
        "TypeError",
        "a chat that handed its work over no longer directs work to branch"
    );
}

#[tokio::test]
async fn scoped_watches_match_only_the_work_they_name() {
    use refact_chat_api::{GoalEvent, GoalLedgerEntry, GoalLedgerOp};
    let (dir, app, _) = fixture().await;
    install(&app).await;
    let root = project_root(&dir);
    let event = |kind: &str| GoalLedgerEntry {
        seq: 1,
        at_ms: 1,
        op: GoalLedgerOp::EventPushed {
            event: GoalEvent {
                at_ms: 1,
                kind: kind.into(),
                text: json!({"attempt": 1}).to_string(),
            },
        },
    };
    let (store, access) = crate::chat::goal_retention::open_store(&root)
        .await
        .unwrap();
    let watched = store
        .import_goal_work(
            &access,
            &refact_work_core::WorkKey::goal("zone-watch:base"),
            "zone-watch",
            json!({"goal": {"content": "watched", "status": "paused"}, "ledger": [event("attempt_interrupted")]}),
        )
        .await
        .unwrap();
    store
        .import_goal_work(
            &access,
            &refact_work_core::WorkKey::goal("zone-other:base"),
            "zone-other",
            json!({"goal": {"content": "other", "status": "paused"}, "ledger": [event("work_landed")]}),
        )
        .await
        .unwrap();
    store.close().await.unwrap();
    let holds = |condition: Value| {
        let app = app.clone();
        async move {
            let code = format!(
                "await engine('chats.wait', any_of=[{}], timeout_secs=0)",
                serde_json::to_string(&condition).unwrap()
            );
            let out = result(&run(&app, &code).await);
            assert_eq!(out["ok"], true, "{code}: {out}");
            out["data"]["satisfied"] == true
        }
    };
    let (custody, state) = (watched.revision.custody, watched.revision.state);
    assert!(holds(json!({"needs_reconciliation": "goal:zone-watch:base"})).await);
    assert!(!holds(json!({"needs_reconciliation": "goal:zone-other:base"})).await);
    assert!(holds(json!({"landed": "goal:zone-other:base"})).await);
    assert!(
        !holds(json!({"landed": "goal:zone-watch:base"})).await,
        "another work's landing is not this one's"
    );
    assert!(!holds(json!({"goal_changed": "goal:zone-watch:base", "since": state})).await);
    assert!(holds(json!({"goal_changed": "goal:zone-watch:base", "since": state - 1})).await);
    assert!(!holds(json!({"custody_changed": "goal:zone-watch:base", "since": custody})).await);
    assert!(holds(json!({"custody_changed": "goal:zone-watch:base", "since": custody - 1})).await);
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.wait', any_of=[{'landed': 'goal:zone-missing:base'}], timeout_secs=0)",
        )
        .await,
        "TypeError",
        "unknown work is an error, never a watch that silently never fires"
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.wait', any_of=[{'goal_changed': 'goal:zone-watch:base'}], timeout_secs=0)",
        )
        .await,
        "TypeError",
        "a change watch needs the revision it was last seen at"
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            "await engine('chats.wait', any_of=[{'idle': 'zone-no-such-chat'}], timeout_secs=0)",
        )
        .await,
        "TypeError",
        "a chat that does not exist is never idle"
    );
    // A chat's own goal is watched through the open chat that holds it.
    let own_root = root.clone();
    let own = other(&app, "zone-own", |s| {
        hold_queue(s);
        s.work_project_root = Some(own_root);
        s.install_goal(
            "agent",
            "zone own work",
            true,
            refact_chat_api::GoalBudget::default(),
        );
    })
    .await;
    let own_work = crate::chat::goal_retention::session_work_id(&*own.lock().await).unwrap();
    assert!(!holds(json!({"landed": own_work})).await);
    own.lock()
        .await
        .goal_push_event(refact_chat_api::GoalEvent {
            at_ms: 1,
            kind: "work_landed".into(),
            text: "{}".into(),
        });
    assert!(
        holds(json!({"landed": own_work})).await,
        "a landing on a chat's own goal fires its watch"
    );
    // A watcher reads how many goal changes the chat recorded from chats.live and waits for more.
    let live = result(&run(&app, "await engine('chats.live')").await);
    let seen = live["data"]["chats"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == "zone-own"))
        .map(|row| row["goal"]["changes"].clone())
        .unwrap_or_default();
    assert!(seen.as_u64().is_some(), "{live}");
    assert!(!holds(json!({"goal_changed": own_work, "since": seen})).await);
    own.lock()
        .await
        .goal_set_status_reason(refact_chat_api::GoalStatus::Paused, "zone pause");
    assert!(
        holds(json!({"goal_changed": own_work, "since": seen})).await,
        "a status change of a chat's own goal fires its change watch"
    );
    assert!(
        !holds(json!({"custody_changed": own_work, "since": 0})).await,
        "an own goal has no custody to change"
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            &format!(
                "await engine('chats.wait', any_of=[{{'goal_changed': 'goal:zone-watch:base', 'since': {}}}], timeout_secs=0)",
                state + 1
            ),
        )
        .await,
        "TypeError",
        "a since ahead of the state revision was never read from it"
    );
    assert_eq!(
        super::chats_risky::refused(
            &app,
            &format!(
                "await engine('chats.wait', any_of=[{{'custody_changed': 'goal:zone-watch:base', 'since': {}}}], timeout_secs=0)",
                custody + 1
            ),
        )
        .await,
        "TypeError",
        "a since ahead of the custody revision was never read from it"
    );
    // The own goal becomes durable work under the same ID: the change count read from chats.live
    // is ahead of the new state revision, so the watch fails visibly instead of never firing.
    assert!(seen.as_u64().is_some_and(|seen| seen > 1), "{seen}");
    let (store, access) = crate::chat::goal_retention::open_store(&root)
        .await
        .unwrap();
    store
        .import_goal_work(
            &access,
            &refact_work_core::WorkKey::goal(own_work.strip_prefix("goal:").unwrap()),
            "zone-own",
            json!({"goal": {"content": "zone own work", "status": "paused"}, "ledger": []}),
        )
        .await
        .unwrap();
    store.close().await.unwrap();
    assert_eq!(
        super::chats_risky::refused(
            &app,
            &format!(
                "await engine('chats.wait', any_of=[{{'goal_changed': '{own_work}', 'since': {seen}}}], timeout_secs=0)"
            ),
        )
        .await,
        "TypeError",
        "an own goal's change count is not the state revision of the durable work it became"
    );
}

/// Release gate 1, first half, through the public functions only: one parent chat creates a
/// worker and chooses its model and parameters, recruits an existing chat with an assignment,
/// exchanges an artifact, revises the worker's history recoverably, reads the stage the worker
/// published, stops one run without stopping goal pursuit and starts a replacement that a retry
/// cannot buy twice. No model runs in tests, so the stopped run is a run identity set as the
/// engine sets it when a turn starts. The durability half (parent loss, restart, recovery,
/// wrong-attempt fencing) is release_gate_parent_loss_and_restart_*.
#[tokio::test]
async fn release_gate_one_chat_orchestrates_workers_through_public_functions() {
    let (_dir, app, _) = fixture().await;
    install(&app).await;
    // Create a worker with its own model and parameters; the keyed create is idempotent.
    let create = "await engine('chats.create', title='zone worker', model='zone/model-a', request_id='worker-1', messages=[{'role':'user','text':'zone first'},{'role':'assistant','text':'zone draft'},{'role':'user','text':'zone migrate the callers'}])";
    let created = automatic_change(&app, create).await;
    assert_eq!(created["ok"], true, "{created}");
    let worker = created["data"]["chat_id"].as_str().unwrap().to_string();
    let again = result(&run(&app, create).await);
    assert_eq!(
        again["data"]["chat_id"],
        worker.as_str(),
        "a repeated keyed create is the same chat: {again}"
    );
    let session = app.chat.sessions.read().await[worker.as_str()].clone();
    assert_eq!(
        session.lock().await.thread.model,
        "zone/model-a",
        "the worker runs the model chosen for it"
    );
    let tuned = automatic_change(
        &app,
        &format!("await engine('chats.set_params', chat_id='{worker}', temperature=0.2)"),
    )
    .await;
    assert_eq!(tuned["ok"], true, "{tuned}");
    assert_eq!(
        session.lock().await.thread.temperature,
        Some(0.2),
        "an idle worker takes its parameters at once: {tuned}"
    );
    // Recruit an existing chat with an assignment.
    let recruit = other(&app, "zone-recruit", hold_queue).await;
    let assigned = automatic_change(
        &app,
        "await engine('chats.mail', chat_id='zone-recruit', kind='assignment', text='review the migration')",
    )
    .await;
    let assignment = assigned["data"]["request_id"].as_str().unwrap().to_string();
    assert_eq!(
        mail_events(&*recruit.lock().await).len(),
        1,
        "the recruit got the assignment as mail"
    );
    // Exchange an artifact by link.
    let written = run_in(
        &app,
        &worker,
        "open(ARTIFACTS_DIR + '/plan.md', 'w').write('callers: 4')",
    )
    .await;
    assert!(
        written.extra["python"]["error"].is_null(),
        "{:?}",
        written.extra
    );
    let imported = automatic_change(
        &app,
        &format!("await engine('chats.import_artifact', link='refact://artifact/{worker}/plan.md', to='worker/plan.md')"),
    )
    .await;
    assert_eq!(
        imported["data"]["link"], "refact://artifact/python-test/worker/plan.md",
        "{imported}"
    );
    // Revise the worker's history; the replaced history stays recoverable.
    let first = session
        .lock()
        .await
        .messages
        .iter()
        .find(|message| message.content.content_text_only() == "zone first")
        .map(|message| message.message_id.clone())
        .unwrap();
    let revised = automatic_change(
        &app,
        &format!("await engine('chats.remove_message', chat_id='{worker}', message_id='{first}')"),
    )
    .await;
    assert_eq!(revised["ok"], true, "{revised}");
    assert!(revised["data"]["revision"].is_string(), "{revised}");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            {
                let s = session.lock().await;
                if s.command_queue.is_empty() && s.commands_taken == 0 {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the worker applies the queued history revision");
    assert!(
        !session
            .lock()
            .await
            .messages
            .iter()
            .any(|message| message.content.content_text_only() == "zone first"),
        "the revision removed the message"
    );
    // Stop one specific run; goal pursuit and the worker itself carry on.
    {
        let mut live = session.lock().await;
        live.install_goal(
            "agent",
            "migrate the callers",
            true,
            refact_chat_api::GoalBudget::default(),
        );
        live.runtime.state = refact_chat_api::SessionState::Generating;
        live.turn_depth = 1;
        live.run_serial = 7001;
    }
    let stopped = automatic_change(
        &app,
        &format!("await engine('chats.abort', chat_id='{worker}', run=7001)"),
    )
    .await;
    assert_eq!(stopped["data"]["aborted"], true, "{stopped}");
    {
        let mut live = session.lock().await;
        assert_eq!(live.goal_status, Some(refact_chat_api::GoalStatus::Active));
        live.turn_depth = 0;
        live.runtime.state = refact_chat_api::SessionState::Idle;
    }
    // The worker publishes its stage with update_goal; the parent reads it from chats.live.
    {
        use crate::tools::tools_description::Tool;
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                16384,
                20,
                false,
                vec![],
                worker.clone(),
                None,
                "model".into(),
                None,
                None,
            )
            .await,
        ));
        let args = std::collections::HashMap::from([(
            "progress".to_string(),
            json!({"position": {"stage": {"label": "Migrating callers"}}}),
        )]);
        crate::tools::tool_update_goal::ToolUpdateGoal {
            config_path: String::new(),
        }
        .tool_execute(ccx, &"stage-call".to_string(), &args)
        .await
        .unwrap();
    }
    let live = result(&run(&app, "await engine('chats.live')").await);
    let row = live["data"]["chats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == worker.as_str())
        .cloned()
        .unwrap();
    assert_eq!(
        row["goal"]["progress"]["position"]["stage"]["label"], "Migrating callers",
        "{row}"
    );
    // Start a replacement; a retry of the same start buys no second turn.
    let replace =
        format!("await engine('chats.regenerate', chat_id='{worker}', request_id='replacement-1')");
    let replaced = automatic_change(&app, &replace).await;
    assert_eq!(replaced["ok"], true, "{replaced}");
    let retried = result(&run(&app, &replace).await);
    assert_eq!(retried["data"]["duplicate"], true, "{retried}");
    let started = replaced["data"]["request_id"].as_str().unwrap().to_string();
    {
        let s = session.lock().await;
        let accepted = s
            .messages
            .iter()
            .filter(|message| crate::chat::keyed_start_of(message) == Some(started.as_str()))
            .count();
        let queued = s
            .command_queue
            .iter()
            .filter(|command| command.client_request_id == started)
            .count();
        assert_eq!(accepted, 1, "the replacement start was accepted once");
        assert!(queued <= 1, "the retried start bought no second turn");
    }
    let listed = result(&run(&app, "await engine('chats.requests', open_only=True)").await);
    assert!(listed["data"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["id"] == assignment.as_str() && row["direction"] == "outgoing"));
}
