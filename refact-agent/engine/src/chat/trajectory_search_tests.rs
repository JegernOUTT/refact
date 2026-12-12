use super::*;
use refact_chat_history::trajectory_ops::COMPRESSION_REPORT_ROLE;
use serde_json::json;

fn msg(role: &str, content: &str) -> Value {
    json!({"role": role, "content": content})
}

fn write_traj(dir: &Path, id: &str, title: &str, messages: Vec<Value>) -> PathBuf {
    let path = dir.join(format!("{id}.json"));
    let body = json!({"id": id, "title": title, "messages": messages, "root_chat_id": id});
    std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
    path
}

fn filler(n: usize) -> Vec<Value> {
    (0..n)
        .map(|i| {
            msg(
                if i % 2 == 0 { "user" } else { "assistant" },
                "lorem ipsum dolor",
            )
        })
        .collect()
}

fn open(dir: &Path, limits: SearchLimits) -> TrajectorySearchIndex {
    TrajectorySearchIndex::open(&dir.join("cache"), dir, limits).unwrap()
}

fn lookup(index: &TrajectorySearchIndex, query: &str, limit: usize) -> Vec<TrajectoryHit> {
    index
        .search(
            &query_terms(query),
            limit,
            SearchMode::Recall {
                exclude_root: "",
                eligible: &|_| true,
            },
        )
        .unwrap()
        .into_iter()
        .map(|(_, hit)| hit)
        .collect()
}

fn search(dir: &Path, query: &str, top_n: usize) -> (Vec<TrajectoryHit>, RefreshStats) {
    let mut index = open(dir, SearchLimits::default());
    let stats = index.refresh().unwrap();
    (lookup(&index, query, top_n), stats)
}

#[test]
fn recall_limit_counts_only_eligible_sources() {
    let dir = tempfile::tempdir().unwrap();
    let mut existing = HashSet::new();
    for i in 0..8 {
        let id = if i < 4 {
            format!("existing-{i}")
        } else {
            format!("denied-{i}")
        };
        let path = write_traj(
            dir.path(),
            &id,
            "relay_cursor",
            vec![msg("user", "relay_cursor")],
        );
        if i < 4 {
            existing.insert(path);
        }
    }
    let expected = write_traj(
        dir.path(),
        "past",
        "Other",
        vec![msg("user", "relay_cursor")],
    );
    let mut index = open(dir.path(), SearchLimits::default());
    index.refresh().unwrap();
    let top = lookup(&index, "relay_cursor", 8);
    assert_eq!(top.len(), 8);
    assert!(top.iter().all(|hit| hit.trajectory_id != "past"));
    let hits = index
        .search(
            &query_terms("relay_cursor"),
            8,
            SearchMode::Recall {
                exclude_root: "",
                eligible: &|path| {
                    !existing.contains(path)
                        && !path
                            .file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with("denied-")
                },
            },
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, expected);
}

#[test]
fn finds_trajectory_and_window_containing_the_terms() {
    let dir = tempfile::tempdir().unwrap();
    let mut messages = vec![msg("system", "flamingo flamingo flamingo")];
    messages.extend(filler(9));
    messages.push(msg("user", "the flamingo parser crashes on unicode"));
    messages.push(msg("assistant", "fixed the flamingo parser"));
    write_traj(dir.path(), "chat-a", "Untitled work", messages);
    write_traj(dir.path(), "chat-b", "Other", filler(6));

    let (hits, _) = search(dir.path(), "flamingo parser", 5);

    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.trajectory_id, "chat-a");
    assert_eq!(hit.title, "Untitled work");
    assert!(hit.message_start <= 10 && hit.message_end >= 11, "{hit:?}");
    assert!(
        hit.message_start >= 1,
        "system messages are not indexed: {hit:?}"
    );
    assert!(hit
        .snippet
        .contains("[msg 10] user: the flamingo parser crashes"));
    assert!(hit
        .snippet
        .contains("[msg 11] assistant: fixed the flamingo parser"));
}

#[test]
fn ranking_prefers_denser_window_and_title_match() {
    let dir = tempfile::tempdir().unwrap();
    write_traj(
        dir.path(),
        "dense",
        "Misc",
        vec![
            msg("user", "kraken deploy kraken rollback kraken"),
            msg("assistant", "kraken done"),
        ],
    );
    write_traj(
        dir.path(),
        "sparse",
        "Misc",
        vec![msg(
            "user",
            "kraken mentioned once among many other unrelated words here",
        )],
    );
    write_traj(
        dir.path(),
        "titled",
        "Kraken migration",
        vec![msg(
            "user",
            "kraken mentioned once among many other unrelated words here",
        )],
    );
    for i in 0..5 {
        write_traj(dir.path(), &format!("noise-{i}"), "Noise", filler(4));
    }

    let (hits, _) = search(dir.path(), "kraken", 5);
    let ids: Vec<&str> = hits.iter().map(|h| h.trajectory_id.as_str()).collect();

    let rank = |id: &str| ids.iter().position(|x| *x == id).unwrap();
    assert_eq!(ids.len(), 3, "{ids:?}");
    assert!(rank("dense") < rank("sparse"), "{ids:?}");
    assert!(rank("titled") < rank("sparse"), "{ids:?}");
    assert!(hits[rank("titled")].score > hits[rank("sparse")].score);
}

#[test]
fn top_n_is_respected_and_zero_returns_nothing() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..6 {
        write_traj(
            dir.path(),
            &format!("t{i}"),
            "T",
            vec![msg("user", "walrus")],
        );
    }
    assert_eq!(search(dir.path(), "walrus", 3).0.len(), 3);
    assert_eq!(search(dir.path(), "walrus", 0).0.len(), 0);
}

#[test]
fn no_match_and_stopword_only_query_return_empty() {
    let dir = tempfile::tempdir().unwrap();
    write_traj(dir.path(), "t", "T", vec![msg("user", "walrus")]);
    assert!(search(dir.path(), "narwhal", 5).0.is_empty());
    assert!(query_terms("the and of").is_empty());
    assert!(search(dir.path(), "the and of", 5).0.is_empty());
}

#[test]
fn updated_file_is_reindexed_and_deleted_file_disappears() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_traj(dir.path(), "live", "T", vec![msg("user", "otter")]);
    write_traj(dir.path(), "other", "T", vec![msg("user", "otter")]);
    let limits = SearchLimits::default();
    let mut index = open(dir.path(), limits);

    assert_eq!(index.refresh().unwrap().read, 2);
    assert!(lookup(&index, "badger", 5).is_empty());
    drop(index);
    let mut index = open(dir.path(), limits);
    assert_eq!(index.refresh().unwrap().read, 0);

    write_traj(
        dir.path(),
        "live",
        "T",
        vec![
            msg("user", "otter"),
            msg("assistant", "badger badger and more"),
        ],
    );
    assert_eq!(index.refresh().unwrap().read, 1);
    let hits = lookup(&index, "badger", 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].trajectory_id, "live");
    assert_eq!((hits[0].message_start, hits[0].message_end), (0, 1));

    std::fs::remove_file(&path).unwrap();
    index.refresh().unwrap();
    assert!(lookup(&index, "badger", 5).is_empty());
    let ids: Vec<_> = lookup(&index, "otter", 5)
        .into_iter()
        .map(|h| h.trajectory_id)
        .collect();
    assert_eq!(ids, vec!["other"]);
}

#[test]
fn nested_chat_folders_are_searched_and_ids_come_from_file_stem() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("root-chat");
    std::fs::create_dir(&nested).unwrap();
    write_traj(&nested, "sub-chat", "Sub", vec![msg("user", "pelican")]);
    std::fs::create_dir(nested.join("python")).unwrap();
    write_traj(
        &nested.join("python"),
        "deep",
        "Deep",
        vec![msg("user", "pelican")],
    );

    let (hits, _) = search(dir.path(), "pelican", 5);
    let ids: Vec<_> = hits.iter().map(|h| h.trajectory_id.as_str()).collect();
    assert_eq!(ids, vec!["sub-chat"]);
}

#[test]
fn hidden_buddy_internal_mismatched_and_invalid_files_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, body: Value| {
        std::fs::write(dir.path().join(name), serde_json::to_vec(&body).unwrap()).unwrap();
    };
    let messages = vec![msg("user", "heron")];
    write("ok.json", json!({"id": "ok", "messages": messages}));
    write(
        "buddy.json",
        json!({"id": "buddy", "buddy_meta": {"x": 1}, "messages": messages}),
    );
    write(
        "task.json",
        json!({"id": "task", "task_meta": {"task_id":"team", "role":"planner"}, "messages": messages}),
    );
    write(
        "trace.json",
        json!({"id": "trace", "link_type": "internal:title_generation", "messages": messages}),
    );
    write(
        "mismatch.json",
        json!({"id": "other", "messages": messages}),
    );
    write(
        ".hidden.json",
        json!({"id": ".hidden", "messages": messages}),
    );
    write("index.json", json!({"id": "index", "messages": messages}));
    std::fs::write(dir.path().join("broken.json"), b"{not json").unwrap();
    std::fs::write(dir.path().join("ok.json.tmp.abc"), b"heron").unwrap();

    let (hits, _) = search(dir.path(), "heron", 10);
    let ids: Vec<_> = hits.iter().map(|h| h.trajectory_id.as_str()).collect();
    assert_eq!(ids, vec!["ok"]);
    assert_eq!(hits[0].title, "Untitled");
}

#[test]
fn compression_reports_and_segment_summaries_are_not_indexed() {
    let dir = tempfile::tempdir().unwrap();
    write_traj(
        dir.path(),
        "c",
        "T",
        vec![
            msg(COMPRESSION_REPORT_ROLE, "ibis"),
            json!({"role": "assistant", "content": "ibis", "extra": {"compression": {"kind": SEGMENT_SUMMARY_KIND}}}),
            msg("context_file", "ibis"),
        ],
    );
    assert!(search(dir.path(), "ibis", 5).0.is_empty());
}

#[test]
fn errors_and_ui_only_messages_are_not_indexed_but_tool_failures_are() {
    let dir = tempfile::tempdir().unwrap();
    write_traj(
        dir.path(),
        "errors",
        "T",
        vec![
            msg("user", "visible question"),
            msg("error", "error_secret"),
            json!({"role": "assistant", "content": "ui_secret", "_ui_only": true}),
            msg("tool", "ordinary tool failure"),
        ],
    );
    assert!(search(dir.path(), "error_secret", 5).0.is_empty());
    assert!(search(dir.path(), "ui_secret", 5).0.is_empty());
    let (hits, _) = search(dir.path(), "failure", 5);
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].message_start, hits[0].message_end), (0, 3));
    assert!(hits[0]
        .snippet
        .contains("[msg 3] tool: ordinary tool failure"));
    assert_eq!(search(dir.path(), "visible", 5).0.len(), 1);
}

#[test]
fn per_trajectory_char_cap_limits_indexed_text() {
    let dir = tempfile::tempdir().unwrap();
    let long = format!("{} tapir", "x ".repeat(100));
    write_traj(
        dir.path(),
        "big",
        "T",
        vec![msg("user", &long), msg("assistant", "condor")],
    );
    let limits = SearchLimits {
        max_chars_per_trajectory: 50,
        ..SearchLimits::default()
    };
    let mut index = open(dir.path(), limits);
    index.refresh().unwrap();

    assert!(lookup(&index, "tapir", 5).is_empty());
    assert!(lookup(&index, "condor", 5).is_empty());
}

#[test]
fn file_size_and_trajectory_count_caps_are_enforced() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..4 {
        write_traj(
            dir.path(),
            &format!("t{i}"),
            "T",
            vec![msg("user", "gecko")],
        );
    }
    let mut index = open(
        dir.path(),
        SearchLimits {
            max_trajectories: 2,
            ..SearchLimits::default()
        },
    );
    let stats = index.refresh().unwrap();
    assert_eq!(stats.over_cap, 2);
    assert_eq!(lookup(&index, "gecko", 10).len(), 2);

    let mut index = open(
        dir.path(),
        SearchLimits {
            max_file_bytes: 10,
            ..SearchLimits::default()
        },
    );
    index.refresh().unwrap();
    assert!(lookup(&index, "gecko", 10).is_empty());
}

#[test]
fn per_query_read_budget_defers_remaining_files_to_later_searches() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..5 {
        write_traj(dir.path(), &format!("t{i}"), "T", vec![msg("user", "lynx")]);
    }
    let limits = SearchLimits {
        max_reads_per_query: 2,
        ..SearchLimits::default()
    };
    let mut index = open(dir.path(), limits);

    let first = index.refresh().unwrap();
    assert_eq!((first.read, first.pending), (2, 3));
    assert_eq!(lookup(&index, "lynx", 10).len(), 2);
    let second = index.refresh().unwrap();
    assert_eq!((second.read, second.pending), (2, 1));
    let third = index.refresh().unwrap();
    assert_eq!((third.read, third.pending), (1, 0));
    assert_eq!(lookup(&index, "lynx", 10).len(), 5);
}

#[test]
fn recall_keeps_the_complete_selected_message_including_newlines() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!("{}\njaguar\n{}", "a".repeat(1000), "b".repeat(1000));
    write_traj(dir.path(), "s", "T", vec![msg("user", &text)]);
    let (hits, _) = search(dir.path(), "jaguar", 5);
    assert_eq!(hits[0].snippet, format!("[msg 0] user: {text}"));
}

#[test]
fn full_history_survives_reopen_with_original_message_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let mut messages = filler(5);
    messages.push(msg("system", "not searchable"));
    let tail = format!("{} tail_marker after the old prefix", "large ".repeat(3000));
    messages.push(msg("assistant", &tail));
    let source = write_traj(dir.path(), "archive", "Older chat", messages);
    for i in 0..1000 {
        write_traj(dir.path(), &format!("recent-{i}"), "Recent", filler(1));
    }
    {
        let mut index = open(dir.path(), SearchLimits::default());
        let stats = index.refresh().unwrap();
        assert_eq!((stats.read, stats.pending, stats.over_cap), (1001, 0, 0));
    }
    let mut index = open(dir.path(), SearchLimits::default());
    assert_eq!(index.refresh().unwrap().read, 0);
    let hits = index
        .search(
            &query_terms("tail_marker"),
            1,
            SearchMode::Recall {
                exclude_root: "",
                eligible: &|_| true,
            },
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, source);
    assert_eq!(hits[0].1.message_end, 6);
    assert_eq!(hits[0].1.snippet, format!("[msg 6] assistant: {tail}"));
}

#[test]
fn targeted_refresh_indexes_only_committed_changes_and_preserves_other_rows() {
    let dir = tempfile::tempdir().unwrap();
    write_traj(dir.path(), "stable", "Old", vec![msg("user", "kingfisher")]);
    let mut index = open(dir.path(), SearchLimits::default());
    index.refresh().unwrap();
    let path = write_traj(dir.path(), "updated", "New", vec![msg("user", "oriole")]);
    write_traj(
        dir.path(),
        "pending",
        "Pending",
        vec![msg("user", "unpublished")],
    );
    let names = HashSet::from(["updated.json".into()]);
    let stats = index.refresh_with(None, Some(&names)).unwrap();
    assert_eq!(stats.read, 1);
    assert_eq!(lookup(&index, "kingfisher", 5).len(), 1);
    assert_eq!(lookup(&index, "oriole", 5).len(), 1);
    assert!(lookup(&index, "unpublished", 5).is_empty());
    std::fs::remove_file(path).unwrap();
    index.refresh_with(None, Some(&names)).unwrap();
    assert_eq!(
        index
            .db
            .query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn recall_reads_committed_batches_and_rechecks_original_while_writer_busy() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_traj(dir.path(), "saved", "Old", vec![msg("user", "kingfisher")]);
    let mut writer = open(dir.path(), SearchLimits::default());
    writer.refresh().unwrap();
    writer.writer.lock().unwrap();
    let _transaction = writer
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    write_traj(
        dir.path(),
        "pending",
        "New",
        vec![msg("user", "kingfisher")],
    );
    let reader = open(dir.path(), SearchLimits::default());
    let hits = lookup(&reader, "kingfisher", 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].trajectory_id, "saved");
    std::fs::remove_file(&path).unwrap();
    assert!(lookup(&reader, "kingfisher", 5).is_empty());
}

#[test]
fn rejects_internal_parts_without_dropping_visible_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    write_traj(
        dir.path(),
        "safe",
        "Ordinary",
        vec![
            msg("event", "forbidden"),
            json!({"role":"assistant", "content":"forbidden", "extra":{"_ui_only":true}}),
            json!({"role":"user", "content":[
                {"m_type":"image/png", "m_content":"forbidden"},
                {"type":"reasoning", "text":"forbidden"},
                {"type":"text", "text":"forbidden", "_ui_only": true},
                {"m_type":"text", "m_content":"visible_neighbor"}
            ]}),
        ],
    );
    assert!(search(dir.path(), "forbidden", 1).0.is_empty());
    let hits = search(dir.path(), "visible_neighbor", 1).0;
    assert_eq!(hits[0].snippet, "[msg 2] user: visible_neighbor");
}

#[tokio::test]
async fn automatic_recall_without_a_memory_model_reads_only_published_project_evidence() {
    use crate::call_validation::{ChatContent, ChatMessage};
    use crate::knowledge::enrichment::{
        lookup_insights, project_memory_model, KnowledgeEnrichmentInput,
    };
    let tmp = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        tmp.path().join("cache"),
        tmp.path().join("config"),
    )
    .await;
    let project = tmp.path().join("project");
    let dir = project.join(".refact/trajectories");
    std::fs::create_dir_all(&dir).unwrap();
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project];
    let project = crate::files_correction::get_project_dirs(gcx.clone()).await[0].clone();
    crate::privacy::load_privacy_if_needed(gcx.clone()).await;
    assert!(project_memory_model(&gcx, Some(&project)).await.is_none());
    index_project(gcx.clone(), project.clone()).await.unwrap();
    let text = format!(
        "The relay_cursor fix\n{}\nverified by the replay test",
        "λ".repeat(9000)
    );
    let source = write_traj(
        &dir,
        "past",
        "Earlier decision",
        vec![msg("assistant", &text)],
    );
    let prompt = ChatMessage::new("user".into(), "Explain the relay_cursor fix".into());
    let input = KnowledgeEnrichmentInput::capture(&[prompt], 0, false, Some("active")).unwrap();
    let lookup = || {
        lookup_insights(
            gcx.clone(),
            input.clone(),
            "active",
            project.clone(),
            "test-model".into(),
        )
    };
    assert!(lookup().await.is_none());
    update_project(
        gcx.clone(),
        project.clone(),
        Some(HashSet::from(["past.json".into()])),
    )
    .await
    .unwrap();
    let context = lookup()
        .await
        .expect("local recall must not require a model");
    assert_eq!(
        context.extra["knowledge_enrichment"]["source"],
        "project_history"
    );
    let ChatContent::ContextFiles(files) = context.content else {
        panic!("expected cited evidence")
    };
    assert_eq!(files.len(), 1);
    assert!(files[0].file_content.contains("messages 0–0"));
    assert!(files[0].file_content.ends_with(&text));
    std::fs::remove_file(source).unwrap();
    assert!(lookup().await.is_none());
}

#[tokio::test]
async fn project_recall_never_crosses_roots_or_returns_current_family() {
    let tmp = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        tmp.path().join("cache"),
        tmp.path().join("config"),
    )
    .await;
    let project = tmp.path().join("project");
    let other = tmp.path().join("other");
    let this_dir = project.join(".refact/trajectories");
    let other_dir = other.join(".refact/trajectories");
    let global_dir = gcx.config_dir.join("trajectories");
    for dir in [&this_dir, &other_dir, &global_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.clone(), other.clone()];
    let project = crate::files_correction::get_project_dirs(gcx.clone()).await[0].clone();
    let expected = write_traj(
        &this_dir,
        "local",
        "Local",
        vec![msg("user", "common_token")],
    );
    for (dir, id) in [
        (&other_dir, "another"),
        (&global_dir, "global"),
        (&this_dir, "active"),
    ] {
        write_traj(dir, id, "common_token", vec![msg("user", "common_token")]);
    }
    let family = this_dir.join("active");
    std::fs::create_dir(&family).unwrap();
    write_traj(
        &family,
        "child",
        "common_token",
        vec![msg("user", "common_token")],
    );
    std::fs::write(
        this_dir.join("legacy.json"),
        json!({
            "id":"legacy", "root_chat_id":"active", "messages":[msg("user", "common_token")],
        })
        .to_string(),
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&global_dir, this_dir.join("linked")).unwrap();
    let (manual, _) = search_saved_trajectories(
        gcx.cache_dir.clone(),
        vec![other_dir, global_dir],
        query_terms("common_token"),
        10,
        SearchLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(manual.len(), 2);
    index_project(gcx.clone(), project.clone()).await.unwrap();
    let hits = recall_project(
        gcx.clone(),
        project,
        "common_token".into(),
        "active".into(),
        10,
        |_| true,
    )
    .await
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].0.canonicalize().unwrap(),
        expected.canonicalize().unwrap()
    );
    assert_eq!(hits[0].1.trajectory_id, "local");
    assert!(index_project(gcx.clone(), gcx.config_dir.clone())
        .await
        .is_err());
}

#[tokio::test]
async fn manual_search_preserves_complete_matching_message_and_line_breaks() {
    let tmp = tempfile::tempdir().unwrap();
    let text = format!(
        "  exact_match\r\n{}final line  \n",
        "line one\n  line two\n".repeat(1000)
    );
    write_traj(tmp.path(), "long", "Chat", vec![msg("tool", &text)]);
    let (hits, _) = search_saved_trajectories(
        tmp.path().join("cache"),
        vec![tmp.path().to_path_buf()],
        query_terms("exact_match"),
        1,
        SearchLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].snippet, format!("[msg 0] tool: {text}"));
}
