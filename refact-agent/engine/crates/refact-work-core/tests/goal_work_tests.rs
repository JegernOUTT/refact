use refact_work_core::store::goals::GoalWorkError;
use refact_work_core::{CoordinationSettings, CoordinationStore, FilesystemKind, ProjectKey, WorkKey};
use serde_json::json;

async fn open(path: &std::path::Path) -> CoordinationStore {
    CoordinationStore::open_on_filesystem(
        path,
        &CoordinationSettings::default(),
        FilesystemKind::Local,
    )
    .await
    .unwrap()
}

/// The read-only goal path opens with SQLITE_OPEN_NOFOLLOW, which refuses a symlink anywhere in
/// the path; macOS spells its temp dir through /var -> /private/var.
fn canonical_tempdir() -> tempfile::TempDir {
    let base = std::env::temp_dir();
    #[cfg(unix)]
    let base = std::fs::canonicalize(base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

#[tokio::test]
async fn goal_survives_reopen_and_only_one_contender_can_adopt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work.sqlite");
    let key = WorkKey::goal("stable-goal");
    let project = ProjectKey::new("workspace");
    let old = open(&path).await;
    let access = old.authorize(project.clone());
    let initial = old
        .import_goal_work(&access, &key, "original", json!({"plan":"first"}))
        .await
        .unwrap();
    let saved = old
        .update_goal_work(
            &access,
            &key,
            initial.revision,
            "original",
            json!({"plan":"current"}),
        )
        .await
        .unwrap();
    let orphan = old
        .change_goal_custody(&access, &key, saved.revision, Some("original"), None)
        .await
        .unwrap();
    old.close().await.unwrap();

    let a = open(&path).await;
    let b = open(&path).await;
    let aa = a.authorize(project.clone());
    let ba = b.authorize(project);
    assert_eq!(
        a.get_goal_work(&aa, &key).await.unwrap(),
        Some(orphan.clone())
    );
    assert_eq!(
        a.goal_work_for_controller(&aa, "original").await.unwrap(),
        None
    );
    let (left, right) = tokio::join!(
        a.change_goal_custody(&aa, &key, orphan.revision, None, Some("left")),
        b.change_goal_custody(&ba, &key, orphan.revision, None, Some("right")),
    );
    let (winner, rejected) = match (left, right) {
        (Ok(winner), Err(rejected)) | (Err(rejected), Ok(winner)) => (winner, rejected),
        other => panic!("expected one winner: {other:?}"),
    };
    assert!(
        matches!(rejected, GoalWorkError::Stale { observed, controller_chat_id }
        if observed == winner.revision && controller_chat_id == winner.controller_chat_id)
    );
    assert_eq!(winner.origin_chat_id, "original");
    assert_eq!(winner.state, json!({"plan":"current"}));
    assert!(matches!(
        a.update_goal_work(
            &aa,
            &key,
            saved.revision,
            "original",
            json!({"plan":"stale"})
        )
        .await,
        Err(GoalWorkError::Stale { .. })
    ));
    assert_eq!(
        a.import_goal_work(&aa, &key, "original", json!({"plan":"first"}))
            .await
            .unwrap(),
        winner
    );
    assert_eq!(
        a.goal_work_for_controller(&aa, winner.controller_chat_id.as_deref().unwrap())
            .await
            .unwrap(),
        Some(winner)
    );
}

#[tokio::test]
async fn count_pruning_preserves_unsettled_goal_attempts_across_reopen() {
    use refact_work_core::{IntentState, LeaseAcquisition, RunIntentRecord};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work.sqlite");
    let settings = CoordinationSettings {
        store_max_run_intents: 1,
        ..CoordinationSettings::default()
    };
    let project = ProjectKey::new("workspace");
    let store = CoordinationStore::open_on_filesystem(&path, &settings, FilesystemKind::Local)
        .await
        .unwrap();
    let access = store.authorize(project.clone());
    let key = WorkKey::goal("recoverable");
    let goal = store
        .import_goal_work(&access, &key, "controller", json!({}))
        .await
        .unwrap();
    let (first, authority) = prepare_goal_attempt(&store, &access, &key.run(1), "first").await;
    store
        .claim_goal_run(&access, &first, goal.revision, "controller", &authority)
        .await
        .unwrap();
    let dispatched = store
        .compare_and_set_run_intent_fenced(
            &access,
            &authority,
            0,
            &first,
            0,
            IntentState::Dispatched,
            0,
        )
        .await
        .unwrap();
    for (name, updated_at_ms) in [("old-terminal", 1), ("new-terminal", 2)] {
        store
            .put_run_intent(
                &access,
                &RunIntentRecord {
                    project: project.clone(),
                    run: WorkKey::background_agent(name).run(1),
                    generation: 3,
                    state: IntentState::Terminal,
                    updated_at_ms,
                },
            )
            .await
            .unwrap();
    }
    let pruned = store.prune(&access).await.unwrap();
    store.close().await.unwrap();

    let reopened = open(&path).await;
    let access = reopened.authorize(project);
    let second = key.run(2);
    let LeaseAcquisition::Acquired(lease) = reopened
        .try_acquire_lease(
            &access,
            &second.lease_key(),
            "second",
            "second",
            0,
            i64::MAX,
        )
        .await
        .unwrap()
    else {
        panic!("fixture must acquire the replacement lease")
    };
    assert!(
        matches!(
            reopened.persist_and_claim_goal_run(
                &access, &second, goal.revision, "controller", &lease.authority(), 0,
            ).await,
            Err(GoalWorkError::PreviousRunUnsettled(run)) if run == first
        ),
        "pruning must not authorize a replacement for an unknown effect"
    );
    assert!(reopened
        .get_run_intent(&access, &second)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        reopened.get_run_intent(&access, &first).await.unwrap(),
        Some(dispatched)
    );
    assert_eq!(pruned.run_intents, 1);
    assert!(reopened
        .get_run_intent(&access, &WorkKey::background_agent("old-terminal").run(1))
        .await
        .unwrap()
        .is_none());
    assert!(reopened
        .get_run_intent(&access, &WorkKey::background_agent("new-terminal").run(1))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn a_replaced_goal_attempt_cannot_write_with_fresh_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work.sqlite");
    let project = ProjectKey::new("workspace");
    let prior = open(&path).await;
    let access = prior.authorize(project.clone());
    let key = WorkKey::goal("same-controller");
    let goal = prior
        .import_goal_work(&access, &key, "controller", json!({"stage":"initial"}))
        .await
        .unwrap();
    let first = prepare_goal_attempt(&prior, &access, &key.run(1), "first").await;
    assert!(matches!(
        prior
            .compare_and_set_run_intent_fenced(
                &access,
                &first.1,
                0,
                &first.0,
                0,
                refact_work_core::IntentState::Dispatched,
                0,
            )
            .await,
        Err(refact_work_core::StoreError::GoalRunIntent(
            "claim the current goal attempt before dispatch"
        ))
    ));
    let first_permit = prior
        .claim_goal_run(&access, &first.0, goal.revision, "controller", &first.1)
        .await
        .unwrap();
    acknowledge_goal_attempt(&prior, &access, &first).await;

    let restarted = open(&path).await;
    let restarted_access = restarted.authorize(project);
    let next = prepare_goal_attempt(&restarted, &restarted_access, &key.run(2), "next").await;
    let next_permit = restarted
        .claim_goal_run(
            &restarted_access,
            &next.0,
            goal.revision,
            "controller",
            &next.1,
        )
        .await
        .unwrap();
    let before_ack = restarted
        .update_goal_work_for_run(
            &restarted_access,
            &next_permit,
            goal.revision.state,
            json!({"stage":"premature"}),
            (),
        )
        .await;
    assert!(matches!(before_ack, Err(GoalWorkError::RunNotAcknowledged)));
    acknowledge_goal_attempt(&restarted, &restarted_access, &next).await;
    let current = restarted
        .update_goal_work_for_run(
            &restarted_access,
            &next_permit,
            goal.revision.state,
            json!({"stage":"current"}),
            (),
        )
        .await
        .unwrap();
    assert_eq!(current.revision.custody, goal.revision.custody);
    assert_eq!(current.controller_chat_id, goal.controller_chat_id);
    assert_eq!(current.revision.state, goal.revision.state + 1);
    assert_eq!(
        prior
            .get_run_intent(&access, &first.0)
            .await
            .unwrap()
            .unwrap()
            .state,
        refact_work_core::IntentState::Acknowledged
    );
    assert!(matches!(
        prior
            .update_goal_work_for_run(
                &access,
                &first_permit,
                current.revision.state,
                json!({"stage":"late"}),
                ()
            )
            .await,
        Err(GoalWorkError::StaleRun {
            last_attempt: 2
        })
    ));
    use refact_work_core::{IntentState, LeaseAcquisition};
    let second = restarted
        .compare_and_set_run_intent_fenced(
            &restarted_access,
            &next.1,
            0,
            &next.0,
            2,
            IntentState::Terminal,
            0,
        )
        .await
        .unwrap();
    assert_eq!(second.state, IntentState::Terminal);
    let third = key.run(3);
    let LeaseAcquisition::Acquired(lease) = restarted
        .try_acquire_lease(
            &restarted_access,
            &third.lease_key(),
            "third",
            "third",
            0,
            i64::MAX,
        )
        .await
        .unwrap()
    else {
        panic!("the fixture must own the third attempt lease")
    };
    let authority = lease.authority();
    assert!(matches!(
        restarted.persist_and_claim_goal_run(
            &restarted_access, &third, current.revision, "controller", &authority, 0,
        ).await,
        Err(GoalWorkError::PreviousRunUnsettled(run)) if run == first.0
    ));
    assert!(restarted
        .get_run_intent(&restarted_access, &third)
        .await
        .unwrap()
        .is_none());
    let settled = prior
        .compare_and_set_run_intent_fenced(
            &access,
            &first.1,
            0,
            &first.0,
            2,
            IntentState::Terminal,
            0,
        )
        .await
        .unwrap();
    assert_eq!(settled.state, IntentState::Terminal);
    let (_, intent, claimed) = restarted
        .persist_and_claim_goal_run(
            &restarted_access,
            &third,
            current.revision,
            "controller",
            &authority,
            1,
        )
        .await
        .unwrap();
    assert_eq!(intent.run, third);
    assert_eq!(intent.state, IntentState::Persisted);
    let mut claimed_current = current;
    claimed_current.last_attempt = 3;
    assert_eq!(claimed, claimed_current);
    assert_eq!(
        prior.get_goal_work(&access, &key).await.unwrap(),
        Some(claimed_current)
    );
}

#[tokio::test]
async fn goal_run_writes_require_the_exact_live_lease_and_current_custody() {
    use refact_work_core::{IntentState, StoreError};

    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("work.sqlite")).await;
    let access = store.authorize(ProjectKey::new("workspace"));
    let other = store.authorize(ProjectKey::new("other-workspace"));
    let key = WorkKey::goal("run-lease");
    let goal = store
        .import_goal_work(&access, &key, "controller", json!({"stage":"initial"}))
        .await
        .unwrap();
    let foreign_goal = store
        .import_goal_work(&other, &key, "controller", json!({"stage":"foreign"}))
        .await
        .unwrap();
    let run = prepare_goal_attempt(&store, &access, &key.run(1), "original-term").await;
    let unrelated = prepare_goal_attempt(
        &store,
        &access,
        &WorkKey::goal("unrelated").run(1),
        "unrelated",
    )
    .await;
    assert!(matches!(
        store
            .claim_goal_run(&access, &run.0, goal.revision, "controller", &unrelated.1)
            .await,
        Err(GoalWorkError::Invalid(_))
    ));
    let permit = store
        .claim_goal_run(&access, &run.0, goal.revision, "controller", &run.1)
        .await
        .unwrap();
    assert!(store
        .compare_and_set_run_intent_fenced(
            &access,
            &unrelated.1,
            0,
            &run.0,
            0,
            IntentState::Dispatched,
            0
        )
        .await
        .is_err());
    assert!(store
        .compare_and_set_run_intent(&access, &run.0, 0, IntentState::Dispatched, 0)
        .await
        .is_err());
    let mut unfenced = store
        .get_run_intent(&access, &run.0)
        .await
        .unwrap()
        .unwrap();
    unfenced.state = IntentState::Acknowledged;
    assert!(store.put_run_intent(&access, &unfenced).await.is_err());
    acknowledge_goal_attempt(&store, &access, &run).await;
    let foreign_run = prepare_goal_attempt(&store, &other, &run.0, "original-term").await;
    store
        .claim_goal_run(
            &other,
            &foreign_run.0,
            foreign_goal.revision,
            "controller",
            &foreign_run.1,
        )
        .await
        .unwrap();
    acknowledge_goal_attempt(&store, &other, &foreign_run).await;
    let changed = json!({"stage":"unexpected"});
    assert!(matches!(
        store
            .update_goal_work_for_run(&other, &permit, goal.revision.state, changed.clone(), ())
            .await,
        Err(GoalWorkError::Store(StoreError::Unauthorized { .. }))
    ));
    let mut claimed_foreign_goal = foreign_goal;
    claimed_foreign_goal.last_attempt = 1;
    assert_eq!(
        store.get_goal_work(&other, &key).await.unwrap(),
        Some(claimed_foreign_goal)
    );

    store.renew_lease(&access, &run.1, 0, 1).await.unwrap();
    assert!(matches!(
        store
            .update_goal_work_for_run(&access, &permit, goal.revision.state, changed.clone(), ())
            .await,
        Err(GoalWorkError::Store(StoreError::LeaseExpired { .. }))
    ));
    assert!(store.release_lease(&access, &run.1).await.unwrap());
    let refact_work_core::LeaseAcquisition::Acquired(reacquired) = store
        .try_acquire_lease(
            &access,
            &run.0.lease_key(),
            "restart",
            "different-token",
            2,
            i64::MAX,
        )
        .await
        .unwrap()
    else {
        panic!("released lease must be acquirable")
    };
    assert_eq!(reacquired.fencing_generation, run.1.fencing_generation);
    assert!(matches!(
        store
            .update_goal_work_for_run(&access, &permit, goal.revision.state, changed.clone(), ())
            .await,
        Err(GoalWorkError::Store(StoreError::LeaseNotHeld { .. }))
    ));
    let mut claimed_goal = goal.clone();
    claimed_goal.last_attempt = 1;
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(claimed_goal)
    );

    let next = prepare_goal_attempt(&store, &access, &key.run(2), "second-term").await;
    let next_permit = store
        .claim_goal_run(&access, &next.0, goal.revision, "controller", &next.1)
        .await
        .unwrap();
    acknowledge_goal_attempt(&store, &access, &next).await;
    let moved = store
        .change_goal_custody(
            &access,
            &key,
            goal.revision,
            Some("controller"),
            Some("replacement"),
        )
        .await
        .unwrap();
    let back = store
        .change_goal_custody(
            &access,
            &key,
            moved.revision,
            Some("replacement"),
            Some("controller"),
        )
        .await
        .unwrap();
    assert!(matches!(
        store.update_goal_work_for_run(&access, &next_permit, back.revision.state, changed, ()).await,
        Err(GoalWorkError::Stale { observed, .. }) if observed == back.revision
    ));
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(back.clone())
    );

    let interrupted = prepare_goal_attempt(&store, &access, &key.run(3), "interrupted").await;
    store
        .claim_goal_run(
            &access,
            &interrupted.0,
            back.revision,
            "controller",
            &interrupted.1,
        )
        .await
        .unwrap();
    let moved = store
        .change_goal_custody(&access, &key, back.revision, Some("controller"), None)
        .await
        .unwrap();
    assert!(matches!(
        store
            .compare_and_set_run_intent_fenced(
                &access,
                &interrupted.1,
                0,
                &interrupted.0,
                0,
                IntentState::Dispatched,
                0,
            )
            .await,
        Err(StoreError::GoalRunIntent(
            "claim the current goal attempt before dispatch"
        ))
    ));
    let back = store
        .change_goal_custody(&access, &key, moved.revision, None, Some("controller"))
        .await
        .unwrap();
    let last = prepare_goal_attempt(&store, &access, &key.run(4), "fourth-term").await;
    let last_permit = store
        .claim_goal_run(&access, &last.0, back.revision, "controller", &last.1)
        .await
        .unwrap();
    acknowledge_goal_attempt(&store, &access, &last).await;
    store
        .compare_and_set_run_intent_fenced(
            &access,
            &last.1,
            0,
            &last.0,
            2,
            IntentState::Terminal,
            0,
        )
        .await
        .unwrap();
    assert!(
        store
            .compare_and_set_run_intent_fenced(
                &access,
                &last.1,
                0,
                &last.0,
                3,
                IntentState::Acknowledged,
                0,
            )
            .await
            .is_err(),
        "a terminal intent must not become authoritative again"
    );
    assert!(matches!(
        store
            .update_goal_work_for_run(
                &access,
                &last_permit,
                back.revision.state,
                back.state.clone(),
                ()
            )
            .await,
        Err(GoalWorkError::RunNotAcknowledged)
    ));
    assert_eq!(
        store.prune_settled_run_intents(&access, 1).await.unwrap(),
        1
    );
    assert!(
        store
            .insert_run_intent_fenced(&access, &last.1, 0, &last.0, 0)
            .await
            .is_err(),
        "pruning must not allow an attempt to be reopened while its lease is still live"
    );
    assert!(store
        .get_run_intent(&access, &last.0)
        .await
        .unwrap()
        .is_none());
    let mut last_claimed = back;
    last_claimed.last_attempt = 4;
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(last_claimed)
    );
}

#[tokio::test]
async fn acknowledged_run_cannot_replace_retained_source_paths() {
    let store = CoordinationStore::open_in_memory(&CoordinationSettings::default())
        .await
        .unwrap();
    let access = store.authorize(ProjectKey::new("workspace"));
    let key = WorkKey::goal("protected-provenance");
    let source_paths = json!(["/project/original.json", "/project/.env-notes"]);
    let initial = json!({"stage": "initial", "source_paths": source_paths});
    let goal = store
        .import_goal_work(&access, &key, "controller", initial)
        .await
        .unwrap();
    let attempt = prepare_goal_attempt(&store, &access, &key.run(1), "first").await;
    let permit = store
        .claim_goal_run(&access, &attempt.0, goal.revision, "controller", &attempt.1)
        .await
        .unwrap();
    acknowledge_goal_attempt(&store, &access, &attempt).await;
    let progress = json!({"stage": "next", "source_paths": source_paths});
    let current = store
        .update_goal_work_for_run(&access, &permit, goal.revision.state, progress.clone(), ())
        .await
        .unwrap();
    assert_eq!(current.state, progress);
    assert_eq!(current.revision.state, goal.revision.state + 1);

    for changed in [
        json!({"stage": "old provenance omitted"}),
        json!({"stage": "old provenance replaced", "source_paths": ["/project/plain.txt"]}),
        json!({"stage": "new provenance not pinned", "source_paths": [
            "/project/original.json", "/project/.env-notes", "/project/.env-new"
        ]}),
    ] {
        assert!(matches!(
            store
                .update_goal_work_for_run(
                    &access,
                    &permit,
                    current.revision.state,
                    changed.clone(),
                    ()
                )
                .await,
            Err(GoalWorkError::Invalid(
                "goal source provenance cannot change while assigned"
            ))
        ));
        assert!(matches!(
            store
                .update_goal_work(&access, &key, current.revision, "controller", changed)
                .await,
            Err(GoalWorkError::Invalid(
                "goal source provenance cannot change while assigned"
            ))
        ));
    }
    assert!(matches!(
        store
            .stop_goal_work_guarded(
                &access,
                &key,
                current.revision,
                "controller",
                json!({"status": "stopped"}),
                (),
            )
            .await,
        Err(GoalWorkError::Invalid(
            "goal source provenance cannot change while assigned"
        ))
    ));
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(current)
    );
    store.validate_goal_run(&access, &permit).await.unwrap();
}

#[tokio::test]
async fn legacy_provenance_repair_can_add_sources_before_adoption() {
    let store = CoordinationStore::open_in_memory(&CoordinationSettings::default())
        .await
        .unwrap();
    let access = store.authorize(ProjectKey::new("workspace"));
    let key = WorkKey::goal("legacy-provenance");
    let record = store
        .retain_unassigned_goal_work(&access, &key, "origin", json!({"stage": "initial"}))
        .await
        .unwrap();
    let source_paths = json!(["/project/original.json"]);
    let upgraded = store
        .upgrade_unassigned_goal_work(
            &access,
            &key,
            record.revision,
            json!({"stage": "initial", "source_paths": source_paths}),
            (),
        )
        .await
        .unwrap();
    assert_eq!(upgraded.state["source_paths"], source_paths);
    assert!(matches!(
        store
            .adopt_goal_work(
                &access,
                &key,
                upgraded.revision,
                "receiver",
                json!({"stage": "adopted"})
            )
            .await,
        Err(GoalWorkError::Invalid(
            "goal source provenance cannot change while assigned"
        ))
    ));
    let adopted = store
        .adopt_goal_work(
            &access,
            &key,
            upgraded.revision,
            "receiver",
            json!({"stage": "adopted", "source_paths": source_paths}),
        )
        .await
        .unwrap();
    assert_eq!(adopted.controller_chat_id.as_deref(), Some("receiver"));
    assert_eq!(adopted.state["source_paths"], source_paths);
}

#[tokio::test]
async fn goal_claim_failure_rolls_back_the_new_intent() {
    use refact_work_core::{IntentState, LeaseAcquisition, StoreError};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work.sqlite");
    let store = open(&path).await;
    let access = store.authorize(ProjectKey::new("workspace"));
    let key = WorkKey::goal("claim-rollback");
    let goal = store
        .import_goal_work(&access, &key, "controller", json!({"stage": "ready"}))
        .await
        .unwrap();
    let run = key.run(1);
    let LeaseAcquisition::Acquired(lease) = store
        .try_acquire_lease(&access, &run.lease_key(), "engine", "owner", 0, i64::MAX)
        .await
        .unwrap()
    else {
        panic!("the fixture must own its attempt lease");
    };
    let authority = lease.authority();
    let fixture = rusqlite::Connection::open(&path).unwrap();
    fixture
        .execute_batch(
            "CREATE TRIGGER reject_claim BEFORE UPDATE OF last_attempt ON goal_work
             BEGIN SELECT RAISE(ABORT, 'claim fixture rejects update'); END;",
        )
        .unwrap();
    let error = store
        .persist_and_claim_goal_run(&access, &run, goal.revision, "controller", &authority, 1)
        .await
        .err()
        .expect("the claim update must fail");
    assert!(
        matches!(error, GoalWorkError::Store(StoreError::Sqlite(detail))
        if detail.contains("claim fixture rejects update"))
    );
    assert!(store.get_run_intent(&access, &run).await.unwrap().is_none());

    fixture.execute_batch("DROP TRIGGER reject_claim;").unwrap();
    let (_, intent, _) = store
        .persist_and_claim_goal_run(&access, &run, goal.revision, "controller", &authority, 2)
        .await
        .unwrap();
    assert_eq!(intent.run, run);
    assert_eq!(intent.state, IntentState::Persisted);
    assert_eq!(
        store.get_run_intent(&access, &run).await.unwrap(),
        Some(intent)
    );
}

#[tokio::test]
async fn unchanged_stop_still_revokes_a_dispatched_attempt() {
    use refact_work_core::{IntentState, StoreError};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work.sqlite");
    let store = open(&path).await;
    let project = ProjectKey::new("workspace");
    let access = store.authorize(project.clone());
    let key = WorkKey::goal("stop-dispatched");
    let stopped_state = json!({"status": "stopped"});
    let goal = store
        .import_goal_work(&access, &key, "controller", stopped_state.clone())
        .await
        .unwrap();
    let (run, lease) = prepare_goal_attempt(&store, &access, &key.run(1), "first").await;
    store
        .claim_goal_run(&access, &run, goal.revision, "controller", &lease)
        .await
        .unwrap();
    let operator = open(&path).await;
    let operator_access = operator.authorize(project);
    let mut stale = goal.revision;
    stale.state -= 1;
    assert!(matches!(
        operator.stop_goal_work_guarded(
            &operator_access, &key, stale, "controller", stopped_state.clone(), (),
        ).await,
        Err(GoalWorkError::Stale { observed, .. }) if observed == goal.revision
    ));
    let dispatched = store
        .compare_and_set_run_intent_fenced(&access, &lease, 0, &run, 0, IntentState::Dispatched, 0)
        .await
        .unwrap();
    assert_eq!(dispatched.state, IntentState::Dispatched);

    let stopped = operator
        .stop_goal_work_guarded(
            &operator_access,
            &key,
            goal.revision,
            "controller",
            stopped_state,
            (),
        )
        .await
        .unwrap();
    let mut claimed_goal = goal;
    claimed_goal.last_attempt = 1;
    assert_eq!(
        stopped, claimed_goal,
        "revocation is independent of projection changes"
    );
    assert!(matches!(
        store
            .compare_and_set_run_intent_fenced(
                &access,
                &lease,
                0,
                &run,
                dispatched.generation,
                IntentState::Acknowledged,
                0,
            )
            .await,
        Err(StoreError::GoalRunIntent(
            "claim the current goal attempt before dispatch"
        ))
    ));
    assert_eq!(
        store.get_run_intent(&access, &run).await.unwrap(),
        Some(dispatched.clone())
    );
    let settled = store
        .compare_and_set_run_intent_fenced(
            &access,
            &lease,
            0,
            &run,
            dispatched.generation,
            IntentState::Terminal,
            0,
        )
        .await
        .unwrap();
    assert_eq!(settled.state, IntentState::Terminal);
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(stopped)
    );
}

async fn prepare_goal_attempt(
    store: &CoordinationStore,
    access: &refact_work_core::ProjectAccess,
    run: &refact_work_core::RunKey,
    owner_token: &str,
) -> (refact_work_core::RunKey, refact_work_core::LeaseAuthority) {
    let refact_work_core::LeaseAcquisition::Acquired(lease) = store
        .try_acquire_lease(
            access,
            &run.lease_key(),
            owner_token,
            owner_token,
            0,
            i64::MAX,
        )
        .await
        .unwrap()
    else {
        panic!("fixture must acquire a run lease")
    };
    let authority = lease.authority();
    let intent = store
        .insert_run_intent_fenced(access, &authority, 0, run, 0)
        .await
        .unwrap();
    assert_eq!(intent.state, refact_work_core::IntentState::Persisted);
    (run.clone(), authority)
}

async fn acknowledge_goal_attempt(
    store: &CoordinationStore,
    access: &refact_work_core::ProjectAccess,
    (run, authority): &(refact_work_core::RunKey, refact_work_core::LeaseAuthority),
) {
    use refact_work_core::IntentState;
    for (generation, state) in [(0, IntentState::Dispatched), (1, IntentState::Acknowledged)] {
        store
            .compare_and_set_run_intent_fenced(access, authority, 0, run, generation, state, 0)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn read_only_controller_recovery_is_project_scoped_and_follows_custody() {
    let dir = canonical_tempdir();
    let path = dir.path().join("work.sqlite");
    let project = ProjectKey::new("workspace");
    let other = ProjectKey::new("other-workspace");
    let key = WorkKey::goal("recoverable-goal");
    let store = open(&path).await;
    let access = store.authorize(project.clone());
    let retained = store
        .retain_unassigned_goal_work(&access, &key, "origin", json!({"stage":"waiting"}))
        .await
        .unwrap();
    assert_eq!(
        CoordinationStore::read_goal_for_controller(&path, &project, "origin", 2000)
            .await
            .unwrap(),
        None,
    );
    let adopted = store
        .adopt_goal_work(
            &access,
            &key,
            retained.revision,
            "replacement",
            json!({"stage":"waiting","status":"paused"}),
        )
        .await
        .unwrap();
    store.close().await.unwrap();

    for (scope, controller, expected) in [
        (&project, "replacement", Some(adopted.clone())),
        (&project, "origin", None),
        (&other, "replacement", None),
    ] {
        assert_eq!(
            CoordinationStore::read_goal_for_controller(&path, scope, controller, 2000)
                .await
                .unwrap(),
            expected,
        );
    }

    let store = open(&path).await;
    let access = store.authorize(project.clone());
    let transferred = store
        .change_goal_custody(
            &access,
            &key,
            adopted.revision,
            Some("replacement"),
            Some("next"),
        )
        .await
        .unwrap();
    assert_eq!(
        CoordinationStore::read_goal_for_controller(&path, &project, "replacement", 2000)
            .await
            .unwrap(),
        None,
    );
    assert_eq!(
        CoordinationStore::read_goal_for_controller(&path, &project, "next", 2000)
            .await
            .unwrap(),
        Some(transferred),
    );
}

#[tokio::test]
async fn adoption_commits_only_the_winning_controllers_prepared_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("work.sqlite");
    let project = ProjectKey::new("workspace");
    let key = WorkKey::goal("retained-goal");
    let left = open(&path).await;
    let right = open(&path).await;
    let left_access = left.authorize(project.clone());
    let right_access = right.authorize(project.clone());
    let retained = left
        .retain_unassigned_goal_work(
            &left_access,
            &key,
            "removed-parent",
            json!({"status":"active"}),
        )
        .await
        .unwrap();

    let (a, b) = tokio::join!(
        left.adopt_goal_work(
            &left_access,
            &key,
            retained.revision,
            "left",
            json!({"status":"paused","witness":"left"})
        ),
        right.adopt_goal_work(
            &right_access,
            &key,
            retained.revision,
            "right",
            json!({"status":"paused","witness":"right"})
        ),
    );
    let (winner, rejection) = match (a, b) {
        (Ok(winner), Err(rejection)) | (Err(rejection), Ok(winner)) => (winner, rejection),
        other => panic!("expected one committed adoption: {other:?}"),
    };
    assert_eq!(winner.origin_chat_id, "removed-parent");
    let controller = winner.controller_chat_id.as_deref().unwrap();
    assert_eq!(
        winner.state,
        json!({"status":"paused","witness":controller})
    );
    assert_eq!(winner.revision.custody, retained.revision.custody + 1);
    assert_eq!(winner.revision.state, retained.revision.state + 1);
    assert_eq!(
        rejection,
        GoalWorkError::Stale {
            observed: winner.revision,
            controller_chat_id: winner.controller_chat_id.clone(),
        }
    );

    left.close().await.unwrap();
    right.close().await.unwrap();
    let reopened = open(&path).await;
    let access = reopened.authorize(project);
    assert_eq!(
        reopened
            .get_goal_work(&access, &key)
            .await
            .unwrap()
            .as_ref(),
        Some(&winner)
    );
    assert_eq!(
        reopened
            .goal_work_for_controller(&access, controller)
            .await
            .unwrap()
            .as_ref(),
        Some(&winner)
    );
    let loser = if controller == "left" {
        "right"
    } else {
        "left"
    };
    assert!(reopened
        .goal_work_for_controller(&access, loser)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn goal_scope_origin_and_existing_controller_are_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("work.sqlite")).await;
    let local = store.authorize(ProjectKey::new("local"));
    let foreign = store.authorize(ProjectKey::new("foreign"));
    let key = WorkKey::goal("goal-1");
    let goal = store
        .import_goal_work(&local, &key, "source", json!({"plan":"original"}))
        .await
        .unwrap();
    store
        .import_goal_work(
            &local,
            &WorkKey::goal("goal-2"),
            "busy",
            json!({"plan":"existing"}),
        )
        .await
        .unwrap();
    assert_eq!(store.get_goal_work(&foreign, &key).await.unwrap(), None);
    assert_eq!(
        store
            .import_goal_work(&local, &key, "other", json!({}))
            .await,
        Err(GoalWorkError::OriginMismatch)
    );
    assert_eq!(
        store
            .change_goal_custody(&local, &key, goal.revision, Some("source"), Some("busy"))
            .await,
        Err(GoalWorkError::ControllerOccupied)
    );
    assert_eq!(store.get_goal_work(&local, &key).await.unwrap(), Some(goal));
}

#[tokio::test]
async fn returning_to_the_same_controller_still_fences_its_old_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("work.sqlite")).await;
    let access = store.authorize(ProjectKey::new("workspace"));
    let key = WorkKey::goal("goal");
    let first = store
        .import_goal_work(&access, &key, "original", json!({"plan":"first"}))
        .await
        .unwrap();
    let away = store
        .change_goal_custody(
            &access,
            &key,
            first.revision,
            Some("original"),
            Some("interim"),
        )
        .await
        .unwrap();
    let back = store
        .change_goal_custody(
            &access,
            &key,
            away.revision,
            Some("interim"),
            Some("original"),
        )
        .await
        .unwrap();
    assert_eq!(back.revision.state, first.revision.state);
    assert_eq!(back.controller_chat_id, first.controller_chat_id);
    assert_eq!(
        store
            .update_goal_work(
                &access,
                &key,
                first.revision,
                "original",
                json!({"plan":"stale"})
            )
            .await,
        Err(GoalWorkError::Stale {
            observed: back.revision,
            controller_chat_id: back.controller_chat_id.clone()
        })
    );
    let current = store
        .update_goal_work(
            &access,
            &key,
            back.revision,
            "original",
            json!({"plan":"current"}),
        )
        .await
        .unwrap();
    assert_eq!(current.revision.custody, back.revision.custody);
    assert_eq!(current.revision.state, back.revision.state + 1);
    assert_eq!(current.state, json!({"plan":"current"}));
    assert_eq!(
        store
            .change_goal_custody(&access, &key, back.revision, Some("original"), None)
            .await,
        Err(GoalWorkError::Stale {
            observed: current.revision,
            controller_chat_id: current.controller_chat_id.clone(),
        })
    );
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(current)
    );
}

#[tokio::test]
async fn existing_v10_goal_recovers_before_and_after_attempt_schema_migration() {
    let dir = canonical_tempdir();
    let path = dir.path().join("work.sqlite");
    let project = ProjectKey::new("workspace");
    let key = WorkKey::goal("v10-goal");
    let state = json!({"stage": "paused"});
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        for migration in &refact_work_core::store::schema::MIGRATIONS[..10] {
            conn.execute_batch(migration).unwrap();
        }
        conn.execute(
            "INSERT INTO goal_work VALUES (?1, ?2, 'origin', 'receiver', 2, 3, ?3)",
            rusqlite::params![project.as_str(), key.id, state.to_string()],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 10).unwrap();
    }
    let recovered = CoordinationStore::read_goal_for_controller(&path, &project, "receiver", 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.key, key);
    assert_eq!(recovered.state, state);
    assert_eq!(recovered.revision.custody, 2);
    assert_eq!(recovered.revision.state, 3);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 10);
    }

    let store = open(&path).await;
    let access = store.authorize(project);
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(recovered.clone())
    );
    let run = prepare_goal_attempt(&store, &access, &key.run(1), "receiver-instance").await;
    let permit = store
        .claim_goal_run(&access, &run.0, recovered.revision, "receiver", &run.1)
        .await
        .unwrap();
    acknowledge_goal_attempt(&store, &access, &run).await;
    let updated = store
        .update_goal_work_for_run(
            &access,
            &permit,
            recovered.revision.state,
            json!({"stage": "resumed"}),
            (),
        )
        .await
        .unwrap();
    assert_eq!(updated.revision.state, 4);
    assert_eq!(updated.revision.custody, 2);
}

#[tokio::test]
async fn v9_database_accepts_goal_work_after_upgrade() {
    let dir = canonical_tempdir();
    let path = dir.path().join("work.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        for migration in &refact_work_core::store::schema::MIGRATIONS[..9] {
            conn.execute_batch(migration).unwrap();
        }
        conn.pragma_update(None, "user_version", 9).unwrap();
    }
    let project = ProjectKey::new("workspace");
    let key = WorkKey::goal("legacy-goal");
    assert_eq!(
        CoordinationStore::read_goal_custody(&path, &project, &key, 100)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        CoordinationStore::read_goal_custody_for_controller(&path, &project, "legacy-chat", 100)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        CoordinationStore::read_goal_for_controller(&path, &project, "legacy-chat", 100)
            .await
            .unwrap(),
        None
    );
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 9);
    }
    let store = open(&path).await;
    let access = store.authorize(project);
    let imported = store
        .import_goal_work(&access, &key, "legacy-chat", json!({"plan":"retained"}))
        .await
        .unwrap();
    assert_eq!(
        store.schema_version().await.unwrap(),
        refact_work_core::SCHEMA_VERSION
    );
    assert_eq!(
        store.get_goal_work(&access, &key).await.unwrap(),
        Some(imported)
    );
}

#[tokio::test]
async fn only_the_directing_chat_hands_work_over_and_only_once() {
    let store = CoordinationStore::open_in_memory(&CoordinationSettings::default())
        .await
        .unwrap();
    let access = store.authorize(ProjectKey::new("workspace"));
    let key = WorkKey::goal("handoff");
    let work = store
        .import_goal_work(&access, &key, "first", json!({"stage": "a"}))
        .await
        .unwrap();
    assert!(matches!(
        store
            .transfer_goal_work_guarded(
                &access,
                &key,
                work.revision,
                "other",
                "second",
                json!({"stage": "b"}),
                ()
            )
            .await,
        Err(GoalWorkError::Stale { .. })
    ));
    let busy = WorkKey::goal("busy-work");
    store
        .import_goal_work(&access, &busy, "busy", json!({"stage": "x"}))
        .await
        .unwrap();
    assert!(matches!(
        store
            .transfer_goal_work_guarded(
                &access,
                &key,
                work.revision,
                "first",
                "busy",
                json!({"stage": "b"}),
                ()
            )
            .await,
        Err(GoalWorkError::ControllerOccupied)
    ));
    let (left, right) = tokio::join!(
        store.transfer_goal_work_guarded(
            &access,
            &key,
            work.revision,
            "first",
            "second",
            json!({"stage": "b"}),
            ()
        ),
        store.transfer_goal_work_guarded(
            &access,
            &key,
            work.revision,
            "first",
            "third",
            json!({"stage": "c"}),
            ()
        ),
    );
    let winner = match (left, right) {
        (
            Ok(winner),
            Err(GoalWorkError::Stale {
                ..
            }),
        )
        | (
            Err(GoalWorkError::Stale {
                ..
            }),
            Ok(winner),
        ) => winner,
        other => panic!("expected one winner: {other:?}"),
    };
    assert_eq!(winner.revision.custody, work.revision.custody + 1);
    assert_eq!(winner.revision.state, work.revision.state + 1);
    assert_eq!(winner.origin_chat_id, "first");
    assert!(
        matches!(
            store
                .update_goal_work(
                    &access,
                    &key,
                    work.revision,
                    "first",
                    json!({"stage": "late"})
                )
                .await,
            Err(GoalWorkError::Stale { .. })
        ),
        "the former controller is fenced from writing"
    );
}
