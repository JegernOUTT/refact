//! Behaviour of the collaboration tools: pure views over fixed snapshots, argument contracts,
//! descriptors and Python bindings, mode exposure, and a round trip through the real store.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use super::*;
use crate::chat::collaboration::{Approval, Decision, Reaction, Reply, Run, Snapshot, Thread};

fn args(value: Value) -> HashMap<String, Value> {
    value.as_object().unwrap().clone().into_iter().collect()
}

fn me() -> Actor {
    Actor::agent("chat-1", "fern-27")
}

fn alice() -> Actor {
    Actor::user("alice", "Alice")
}

fn bob() -> Actor {
    Actor::user("bob", "Bob")
}

fn reply(id: &str, author: &Actor, at: u64, body: &str) -> Reply {
    Reply {
        id: id.into(),
        author: author.clone(),
        body: body.into(),
        created_at_ms: at,
        ..Default::default()
    }
}

fn thread(id: &str, message_id: &str, replies: Vec<Reply>) -> Thread {
    Thread {
        id: id.into(),
        message_id: message_id.into(),
        replies,
        ..Default::default()
    }
}

fn reaction(message_id: &str, emoji: &str, actor: Actor) -> Reaction {
    Reaction {
        message_id: message_id.into(),
        emoji: emoji.into(),
        actor,
    }
}

fn decision(id: &str, message_id: &str, body: &str, author: Actor, at: u64) -> Decision {
    Decision {
        id: id.into(),
        message_id: message_id.into(),
        body: body.into(),
        author,
        created_at_ms: at,
        ..Default::default()
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

/// Three threads (newest activity t1, t2, t3), reactions, decisions and runs.
fn fixture() -> Snapshot {
    let mut t1 = thread(
        "t1",
        "m1",
        vec![
            reply("r1", &alice(), 100, "SECRET-ONE alpha"),
            reply("r2", &bob(), 300, "SECRET-TWO beta"),
        ],
    );
    t1.unread = 2;
    let mut t2 = thread("t2", "m2", vec![reply("r3", &me(), 200, "SECRET-THREE")]);
    t2.following = true;
    t2.anchor = Some(Anchor {
        kind: "code_range".into(),
        resource: "src/lib.rs".into(),
        revision: "abc123".into(),
        selection: "x".repeat(LIST_SELECTION_CHARS + 100),
    });
    let t3 = thread("t3", "m3", vec![reply("r4", &alice(), 50, "old")]);

    let mut accepted = decision(
        "d1",
        "m1",
        "Use SQLite for the store.\nBecause it ships.",
        alice(),
        400,
    );
    accepted.sources = strings(&["r1", "m1"]);
    accepted.scope = "chat".into();
    accepted.status = "accepted".into();
    let mut proposed = decision("d2", "m1", "SECRET-DECISION Use Postgres", me(), 500);
    proposed.sources = strings(&["r2", "d1", "nope"]);
    proposed.scope = "thread".into();
    proposed.status = "proposed".into();
    proposed.supersedes = Some("d1".into());
    let mut rejected = decision("d3", "m2", "Rejected idea", bob(), 450);
    rejected.sources = strings(&["m2"]);
    rejected.scope = "project".into();
    rejected.status = "rejected".into();

    Snapshot {
        chat_id: "chat-1".into(),
        revision: 7,
        me: me(),
        members: vec![alice(), bob()],
        threads: vec![t3, t1, t2],
        reactions: vec![
            reaction("r1", "👍", alice()),
            reaction("r1", "👍", me()),
            reaction("r1", "🎉", bob()),
            reaction("m1", "👀", bob()),
        ],
        decisions: vec![accepted, proposed, rejected],
        runs: vec![
            Run {
                id: "run0".into(),
                thread_id: "t1".into(),
                status: "completed".into(),
                mode: "independent".into(),
                turns: 1,
                turn_cap: 100,
                ..Default::default()
            },
            Run {
                id: "run1".into(),
                thread_id: "t2".into(),
                question_id: "r3".into(),
                requester_id: "alice".into(),
                status: "waiting".into(),
                mode: "discussion".into(),
                models: strings(&["model-a", "model-b"]),
                turns: 3,
                turn_cap: 100,
                detail: Some("inspecting eval.py ".repeat(60)),
                approval: Some(Approval {
                    id: "ap1".into(),
                    text: "run shell".into(),
                    owner_id: "alice".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn thread_ids(out: &ListThreadsOutput) -> Vec<String> {
    out.threads
        .iter()
        .map(|thread| thread.thread_id.clone())
        .collect()
}

fn reply_ids(out: &ReadThreadOutput) -> Vec<String> {
    out.replies.iter().map(|reply| reply.id.clone()).collect()
}

fn decision_ids(out: &ListDecisionsOutput) -> Vec<String> {
    out.decisions
        .iter()
        .map(|decision| decision.decision_id.clone())
        .collect()
}

#[test]
fn listing_threads_never_carries_reply_or_decision_bodies() {
    let out = list_threads_view(&fixture(), &ThreadQuery::parse(&args(json!({}))).unwrap());
    let text = serde_json::to_string(&out).unwrap();
    for secret in [
        "SECRET-ONE",
        "SECRET-TWO",
        "SECRET-THREE",
        "SECRET-DECISION",
        "eval.py",
    ] {
        assert!(
            !text.contains(secret),
            "{secret} leaked into list_threads: {text}"
        );
    }
    assert_eq!(
        (out.chat_id.as_str(), out.revision, out.total),
        ("chat-1", 7, 3)
    );
    assert_eq!(
        thread_ids(&out),
        ["t1", "t2", "t3"],
        "newest activity first"
    );
    let t1 = &out.threads[0];
    assert_eq!(
        (t1.message_id.as_str(), t1.replies, t1.unread),
        ("m1", 2, 2)
    );
    assert_eq!(t1.participants, ["Alice", "Bob"]);
    assert_eq!(t1.last_author.as_ref().unwrap().id, "bob");
    assert_eq!(t1.last_activity_ms, 300);
    assert_eq!(t1.decisions, 2);
    assert_eq!(t1.runs.len(), 1);
    assert_eq!(t1.runs[0].status, "completed");
    let anchor = out.threads[1].anchor.as_ref().unwrap();
    assert!(anchor.selection_truncated);
    assert_eq!(anchor.selection.chars().count(), LIST_SELECTION_CHARS);
    assert_eq!(anchor.kind, "code_range");
    assert!(out.threads[2].anchor.is_none());
}

#[test]
fn thread_listing_filters_and_pages_without_clamping_totals() {
    let snapshot = fixture();
    let view =
        |value: Value| list_threads_view(&snapshot, &ThreadQuery::parse(&args(value)).unwrap());
    assert_eq!(thread_ids(&view(json!({"filter": "unread"}))), ["t1"]);
    assert_eq!(thread_ids(&view(json!({"filter": "following"}))), ["t2"]);
    assert_eq!(thread_ids(&view(json!({"filter": "active"}))), ["t2"]);
    assert_eq!(thread_ids(&view(json!({"filter": "all"}))).len(), 3);
    assert_eq!(thread_ids(&view(json!({"message_id": "m3"}))), ["t3"]);
    assert_eq!(thread_ids(&view(json!({"since_ms": 150}))), ["t1", "t2"]);
    let first = view(json!({"limit": 2}));
    assert_eq!(thread_ids(&first), ["t1", "t2"]);
    assert_eq!((first.total, first.next_offset), (3, Some(2)));
    let second = view(json!({"limit": 2, "offset": 2}));
    assert_eq!(thread_ids(&second), ["t3"]);
    assert_eq!(second.next_offset, None);
    let beyond = view(json!({"offset": 10}));
    assert!(beyond.threads.is_empty());
    assert_eq!(
        (beyond.total, beyond.offset, beyond.next_offset),
        (3, 3, None)
    );
    assert!(ThreadQuery::parse(&args(json!({"filter": "mine"}))).is_err());
}

#[test]
fn read_thread_pages_forward_and_back_from_the_newest_reply() {
    let author = alice();
    let replies = (0..5)
        .map(|index| {
            reply(
                &format!("r{index}"),
                &author,
                index * 10,
                &format!("body {index}"),
            )
        })
        .collect();
    let snapshot = Snapshot {
        chat_id: "chat-1".into(),
        threads: vec![thread("t", "m", replies)],
        ..Default::default()
    };
    let read = |value: Value| {
        read_thread_view(&snapshot, &me(), &ReadQuery::parse(&args(value)).unwrap()).unwrap()
    };
    let page = read(json!({"thread_id": "t", "limit": 2}));
    assert_eq!(reply_ids(&page), ["r0", "r1"]);
    assert_eq!(
        (page.next_offset, page.truncated, page.total_replies),
        (Some(2), false, 5)
    );
    assert_eq!(
        reply_ids(&read(json!({"thread_id": "t", "limit": 2, "offset": 2}))),
        ["r2", "r3"]
    );
    let last = read(json!({"thread_id": "t", "limit": 2, "offset": 4}));
    assert_eq!(
        (reply_ids(&last), last.next_offset),
        (vec!["r4".to_string()], None)
    );
    let tail = read(json!({"message_id": "m", "limit": 2, "tail": true}));
    assert_eq!(
        (reply_ids(&tail), tail.next_offset),
        (strings(&["r3", "r4"]), Some(2))
    );
    let tail = read(json!({"message_id": "m", "limit": 2, "tail": "true", "offset": 2}));
    assert_eq!(
        (reply_ids(&tail), tail.next_offset),
        (strings(&["r1", "r2"]), Some(4))
    );
    let tail = read(json!({"message_id": "m", "limit": 2, "tail": true, "offset": 4}));
    assert_eq!(
        (reply_ids(&tail), tail.next_offset),
        (strings(&["r0"]), None)
    );
    let past = read(json!({"thread_id": "t", "offset": 9}));
    assert!(past.replies.is_empty() && past.next_offset.is_none());
}

#[test]
fn read_thread_clips_bodies_and_ends_the_page_at_its_output_budget() {
    let author = alice();
    let long = "y".repeat(MAX_REPLY_BODY_CHARS + 500);
    let replies = (0..10)
        .map(|index| reply(&format!("r{index}"), &author, index, &long))
        .collect();
    let snapshot = Snapshot {
        threads: vec![thread("t", "m", replies)],
        ..Default::default()
    };
    let read = |value: Value| {
        read_thread_view(&snapshot, &me(), &ReadQuery::parse(&args(value)).unwrap()).unwrap()
    };
    let per_page = MAX_PAGE_BODY_CHARS / MAX_REPLY_BODY_CHARS;
    let page = read(json!({"thread_id": "t", "limit": 10}));
    assert_eq!(page.replies.len(), per_page);
    assert_eq!(page.next_offset, Some(per_page as u64));
    assert!(page.truncated);
    for reply in &page.replies {
        assert!(reply.body_truncated);
        assert_eq!(reply.body.chars().count(), MAX_REPLY_BODY_CHARS);
        assert!(reply.body.ends_with('…'));
    }
    let tail = read(json!({"thread_id": "t", "limit": 10, "tail": true}));
    assert_eq!(
        tail.replies.first().unwrap().id,
        format!("r{}", 10 - per_page)
    );
    assert_eq!(tail.replies.last().unwrap().id, "r9");
    assert_eq!(tail.next_offset, Some(per_page as u64));
}

#[test]
fn read_thread_shows_reactions_runs_and_decisions_of_that_thread_only() {
    let snapshot = fixture();
    let read = |value: Value| {
        read_thread_view(&snapshot, &me(), &ReadQuery::parse(&args(value)).unwrap()).unwrap()
    };
    let out = read(json!({"thread_id": "t1"}));
    assert_eq!(reply_ids(&out), ["r1", "r2"]);
    assert_eq!(out.replies[0].body, "SECRET-ONE alpha");
    assert_eq!(out.replies[0].author.name, "Alice");
    let thumbs = &out.replies[0].reactions[0];
    assert_eq!(
        (thumbs.emoji.as_str(), thumbs.count, thumbs.mine),
        ("👍", 2, true)
    );
    assert_eq!(thumbs.actors, ["Alice", "fern-27"]);
    let party = &out.replies[0].reactions[1];
    assert_eq!(
        (party.emoji.as_str(), party.count, party.mine),
        ("🎉", 1, false)
    );
    assert!(out.replies[1].reactions.is_empty());
    assert_eq!(out.message_reactions.len(), 1);
    assert_eq!(out.message_reactions[0].emoji, "👀");
    let decisions: Vec<&str> = out
        .decisions
        .iter()
        .map(|d| d.decision_id.as_str())
        .collect();
    assert_eq!(decisions, ["d1", "d2"]);
    assert_eq!(out.runs.len(), 1);
    assert_eq!(out.runs[0].run_id, "run0");

    let out = read(json!({"message_id": "m2"}));
    assert_eq!(out.thread_id, "t2");
    let run = &out.runs[0];
    assert!(run.waiting_for_approval);
    assert_eq!(run.models, ["model-a", "model-b"]);
    assert_eq!(
        run.detail.as_ref().unwrap().chars().count(),
        MAX_DETAIL_CHARS
    );
    let anchor = out.anchor.as_ref().unwrap();
    assert!(!anchor.selection_truncated);
    assert_eq!(anchor.selection.chars().count(), LIST_SELECTION_CHARS + 100);
}

#[test]
fn read_thread_needs_one_existing_thread_target() {
    assert!(ReadQuery::parse(&args(json!({}))).is_err());
    assert!(ReadQuery::parse(&args(json!({"thread_id": "t1", "message_id": "m1"}))).is_err());
    let snapshot = fixture();
    let read = |value: Value| {
        read_thread_view(&snapshot, &me(), &ReadQuery::parse(&args(value)).unwrap()).unwrap_err()
    };
    assert!(read(json!({"thread_id": "nope"})).contains("list_threads"));
    assert!(read(json!({"message_id": "r1"})).contains("thread reply"));
    assert!(read(json!({"message_id": "m9"})).contains("has no thread"));
}

#[test]
fn reaction_results_come_from_the_committed_snapshot() {
    let snapshot = fixture();
    let out = reaction_view(&snapshot, &me(), "r1", "👍", true, false).unwrap();
    assert!(out.reacted && out.changed);
    assert_eq!((out.count, out.revision), (2, 7));
    let out = reaction_view(&snapshot, &me(), "r1", "👍", true, true).unwrap();
    assert!(out.reacted && !out.changed);
    let out = reaction_view(&snapshot, &me(), "r1", "🎉", false, false).unwrap();
    assert!(!out.reacted && !out.changed);
    assert_eq!(out.count, 1, "Bob's reaction stays and still counts");
    // A change the store did not apply is reported, never claimed.
    assert!(reaction_view(&snapshot, &me(), "r1", "🎉", true, false).is_err());
    assert!(reaction_view(&snapshot, &me(), "r1", "👍", false, true).is_err());
    // A person whose id equals this chat's id is still not this chat's agent.
    let namesake = Actor::user("chat-1", "fern-27");
    assert!(!has_reaction(&snapshot, &namesake, "r1", "👍"));
    assert!(has_reaction(&snapshot, &me(), "r1", "👍"));
}

#[test]
fn decision_listing_hides_bodies_unless_a_preview_is_requested() {
    let snapshot = fixture();
    let list =
        |value: Value| list_decisions_view(&snapshot, &DecisionQuery::parse(&args(value)).unwrap());
    let out = list(json!({}));
    let text = serde_json::to_string(&out).unwrap();
    assert!(
        !text.contains("SECRET-DECISION") && !text.contains("SQLite"),
        "{text}"
    );
    assert_eq!(decision_ids(&out), ["d2", "d3", "d1"], "newest first");
    let d2 = &out.decisions[0];
    assert_eq!((d2.sources, d2.supersedes.as_deref()), (3, Some("d1")));
    assert_eq!(
        (d2.author.id.as_str(), d2.author.kind.as_str()),
        ("chat-1", "agent")
    );
    assert!(out
        .decisions
        .iter()
        .all(|decision| decision.preview.is_none()));

    let previewed = list(json!({"preview": true}));
    assert_eq!(
        previewed.decisions[2].preview.as_deref(),
        Some("Use SQLite for the store. Because it ships.")
    );
    assert_eq!(decision_ids(&list(json!({"status": "accepted"}))), ["d1"]);
    assert_eq!(decision_ids(&list(json!({"status": "all"}))).len(), 3);
    assert_eq!(decision_ids(&list(json!({"scope": "project"}))), ["d3"]);
    assert_eq!(
        decision_ids(&list(json!({"message_id": "m1"}))),
        ["d2", "d1"]
    );
    let page = list(json!({"limit": 1, "offset": 1}));
    assert_eq!(
        (decision_ids(&page), page.next_offset),
        (strings(&["d3"]), Some(2))
    );
    assert!(DecisionQuery::parse(&args(json!({"status": "open"}))).is_err());
    assert!(DecisionQuery::parse(&args(json!({"scope": "galaxy"}))).is_err());
}

#[test]
fn decision_previews_are_short_single_lines() {
    let mut long = decision("d", "m", &"word ".repeat(100), alice(), 1);
    long.status = "proposed".into();
    let snapshot = Snapshot {
        decisions: vec![long],
        ..Default::default()
    };
    let out = list_decisions_view(
        &snapshot,
        &DecisionQuery::parse(&args(json!({"preview": true}))).unwrap(),
    );
    let preview = out.decisions[0].preview.clone().unwrap();
    assert_eq!(preview.chars().count(), PREVIEW_CHARS);
    assert!(preview.ends_with('…') && !preview.contains('\n'));
}

#[test]
fn reading_a_decision_resolves_its_sources_and_supersession() {
    let snapshot = fixture();
    let d2 = read_decision_view(&snapshot, "d2").unwrap().decision;
    assert_eq!(d2.body, "SECRET-DECISION Use Postgres");
    assert_eq!(
        (d2.status.as_str(), d2.scope.as_str()),
        ("proposed", "thread")
    );
    let sources: Vec<(&str, &str, Option<&str>)> = d2
        .sources
        .iter()
        .map(|source| {
            (
                source.id.as_str(),
                source.kind.as_str(),
                source.thread_id.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        sources,
        [
            ("r2", "reply", Some("t1")),
            ("d1", "decision", Some("t1")),
            ("nope", "unknown", None)
        ]
    );
    assert_eq!(d2.sources[0].author.as_ref().unwrap().id, "bob");
    assert_eq!(d2.sources[0].created_at_ms, Some(300));
    assert!(d2.sources[2].author.is_none());
    assert_eq!(d2.supersedes.as_deref(), Some("d1"));

    let d1 = read_decision_view(&snapshot, "d1").unwrap().decision;
    assert_eq!(d1.superseded_by, ["d2"]);
    let kinds: Vec<&str> = d1
        .sources
        .iter()
        .map(|source| source.kind.as_str())
        .collect();
    assert_eq!(kinds, ["reply", "message"]);
    assert_eq!(d1.sources[1].thread_id.as_deref(), Some("t1"));
    assert!(read_decision_view(&snapshot, "d9")
        .unwrap_err()
        .contains("list_decisions"));
}

#[test]
fn proposals_default_to_their_anchor_and_the_narrowest_scope() {
    let proposal =
        Proposal::parse(&args(json!({"message_id": "m1", "body": "  Ship it  "}))).unwrap();
    assert_eq!(proposal.body, "Ship it");
    assert_eq!(proposal.sources, ["m1"]);
    assert_eq!(
        (proposal.scope.as_str(), proposal.supersedes.clone()),
        ("thread", None)
    );
    assert_eq!(
        proposal.command("req-1"),
        json!({"type": "propose", "request_id": "req-1", "message_id": "m1", "body": "Ship it", "sources": ["m1"], "scope": "thread"})
    );
    let proposal = Proposal::parse(&args(json!({
        "message_id": "m1",
        "body": "b",
        "sources": "[\"r1\", \"r2\", \"r1\"]",
        "scope": "project",
        "supersedes": "d1"
    })))
    .unwrap();
    assert_eq!(proposal.sources, ["r1", "r2"]);
    assert_eq!(
        proposal.command("req-2"),
        json!({"type": "propose", "request_id": "req-2", "message_id": "m1", "body": "b", "sources": ["r1", "r2"], "scope": "project", "supersedes": "d1"})
    );
}

#[test]
fn proposals_reject_invalid_content_before_reaching_the_store() {
    let error = |value: Value| Proposal::parse(&args(value)).unwrap_err();
    assert!(error(json!({"body": "b"})).contains("message_id"));
    assert!(error(json!({"message_id": "m1"})).contains("body"));
    assert!(error(json!({"message_id": "m1", "body": "   "})).contains("body"));
    assert!(error(json!({"message_id": "m1", "body": 5})).contains("body"));
    let too_long = "z".repeat(collaboration::workflow::MAX_BODY_CHARS + 1);
    assert!(error(json!({"message_id": "m1", "body": too_long})).contains("longer"));
    let many: Vec<String> = (0..=collaboration::workflow::MAX_SOURCES)
        .map(|index| format!("r{index}"))
        .collect();
    assert!(error(json!({"message_id": "m1", "body": "b", "sources": many})).contains("at most"));
    assert!(error(json!({"message_id": "m1", "body": "b", "sources": [1]})).contains("list"));
    assert!(error(json!({"message_id": "m1", "body": "b", "sources": [""]})).contains("empty"));
    assert!(error(json!({"message_id": "m1", "body": "b", "sources": "r1"})).contains("list"));
    assert!(error(json!({"message_id": "m1", "body": "b", "scope": "galaxy"})).contains("scope"));
}

#[test]
fn the_proposal_view_finds_the_recorded_decision_or_fails() {
    let snapshot = fixture();
    let proposal = Proposal {
        message_id: "m1".into(),
        body: "SECRET-DECISION Use Postgres".into(),
        sources: strings(&["r2", "d1", "nope"]),
        scope: "thread".into(),
        supersedes: Some("d1".into()),
    };
    let out = proposed_decision_view(&snapshot, &me(), &proposal).unwrap();
    assert_eq!(
        (out.decision_id.as_str(), out.status.as_str()),
        ("d2", "proposed")
    );
    assert_eq!((out.chat_id.as_str(), out.revision), ("chat-1", 7));
    // Someone else's decision with the same text is not this agent's proposal.
    let namesake = Actor::user("chat-1", "fern-27");
    assert!(proposed_decision_view(&snapshot, &namesake, &proposal).is_err());
    let missing = Proposal {
        body: "never recorded".into(),
        ..proposal
    };
    assert!(proposed_decision_view(&snapshot, &me(), &missing).is_err());
}

#[test]
fn every_tool_rejects_arguments_that_would_pick_another_chat_or_identity() {
    for kind in CollaborationTool::ALL {
        for key in ["chat_id", "actor", "author", "as_user", "request_id"] {
            let unknown = HashMap::from([(key.to_string(), json!("x"))]);
            let error = reject_unknown(kind, &unknown).unwrap_err();
            assert!(
                error.contains(&format!("`{key}`")) && error.contains(kind.name()),
                "{error}"
            );
        }
        let schema = kind.input_schema();
        let properties = schema["properties"].as_object().unwrap();
        let declared: HashMap<String, Value> = properties
            .keys()
            .map(|key| (key.clone(), Value::Null))
            .collect();
        reject_unknown(kind, &declared).unwrap();
        let mut allowed = kind.allowed_args().to_vec();
        allowed.sort_unstable();
        let mut listed: Vec<&str> = properties.keys().map(String::as_str).collect();
        listed.sort_unstable();
        assert_eq!(allowed, listed, "{}", kind.name());
        for required in schema["required"].as_array().unwrap() {
            assert!(properties.contains_key(required.as_str().unwrap()));
        }
    }
}

#[test]
fn reactions_need_one_real_emoji_and_a_target() {
    assert_eq!(validate_emoji(" 👍 ").unwrap(), "👍");
    assert_eq!(validate_emoji("👩‍💻").unwrap(), "👩‍💻");
    assert_eq!(validate_emoji("✅").unwrap(), "✅");
    let flood = "🎉".repeat(MAX_EMOJI_CHARS + 1);
    for bad in ["", "   ", ":+1:", "ok", "👍 👍", "👍\u{7}", flood.as_str()] {
        assert!(validate_emoji(bad).is_err(), "{bad:?}");
    }
    assert_eq!(
        reaction_args(&args(json!({"message_id": "r1", "emoji": "👍"}))).unwrap(),
        ("r1".to_string(), "👍".to_string())
    );
    assert!(reaction_args(&args(json!({"message_id": "r1"}))).is_err());
    assert!(reaction_args(&args(json!({"emoji": "👍"}))).is_err());
    assert!(reaction_args(&args(json!({"message_id": "r1", "emoji": 1}))).is_err());
    let long_id = "i".repeat(MAX_ID_CHARS + 1);
    assert!(reaction_args(&args(json!({"message_id": long_id, "emoji": "👍"}))).is_err());
}

#[test]
fn page_arguments_are_validated_not_clamped() {
    let parse = |value: Value| ThreadQuery::parse(&args(value));
    let defaults = parse(json!({})).unwrap();
    assert_eq!(
        (defaults.offset, defaults.limit, defaults.filter.as_str()),
        (0, DEFAULT_LIMIT, "all")
    );
    assert_eq!(
        parse(json!({"limit": "5", "offset": "3"})).unwrap().limit,
        5
    );
    assert_eq!(parse(json!({"limit": MAX_LIMIT})).unwrap().limit, MAX_LIMIT);
    for bad in [
        json!({"limit": 0}),
        json!({"limit": MAX_LIMIT + 1}),
        json!({"limit": -1}),
        json!({"offset": "abc"}),
        json!({"offset": 1.5}),
        json!({"since_ms": "yesterday"}),
        json!({"message_id": 7}),
    ] {
        assert!(parse(bad.clone()).is_err(), "{bad}");
    }
    assert!(ReadQuery::parse(&args(json!({"thread_id": "t", "tail": "maybe"}))).is_err());
}

#[test]
fn write_request_ids_are_stable_per_tool_call_and_never_shortened() {
    assert_eq!(
        request_id("chat-1", "call-7").unwrap(),
        "tool:chat-1:call-7"
    );
    assert_eq!(
        request_id("chat-1", " call-7 ").unwrap(),
        request_id("chat-1", "call-7").unwrap()
    );
    assert_ne!(
        request_id("chat-1", "call-7").unwrap(),
        request_id("chat-1", "call-8").unwrap()
    );
    assert_ne!(
        request_id("chat-1", "call-7").unwrap(),
        request_id("chat-2", "call-7").unwrap()
    );
    assert!(request_id("chat-1", "  ")
        .unwrap_err()
        .contains("idempotent"));
    let fits = "x".repeat(MAX_REQUEST_ID_CHARS - "tool:chat-1:".len());
    assert_eq!(
        request_id("chat-1", &fits).unwrap(),
        format!("tool:chat-1:{fits}")
    );
    // Longer ids are digested, deterministically and without sharing a prefix-cut key.
    let long_a = format!("{fits}-a");
    let long_b = format!("{fits}-b");
    let digested = request_id("chat-1", &long_a).unwrap();
    assert!(digested.starts_with("tool:sha256:"), "{digested}");
    assert!(digested.chars().count() <= MAX_REQUEST_ID_CHARS);
    assert_eq!(digested, request_id("chat-1", &long_a).unwrap());
    assert_ne!(digested, request_id("chat-1", &long_b).unwrap());
    assert_ne!(digested, request_id("chat-2", &long_a).unwrap());
}

#[test]
fn descriptors_split_reads_from_writes_and_declare_their_outputs() {
    let names: Vec<&str> = CollaborationTool::ALL
        .iter()
        .map(|kind| kind.name())
        .collect();
    assert_eq!(
        names,
        [
            "list_threads",
            "read_thread",
            "add_reaction",
            "remove_reaction",
            "list_decisions",
            "read_decision",
            "propose_decision"
        ]
    );
    let read_only: Vec<&str> = CollaborationTool::ALL
        .iter()
        .filter(|kind| kind.is_read_only())
        .map(|kind| kind.name())
        .collect();
    assert_eq!(
        read_only,
        [
            "list_threads",
            "read_thread",
            "list_decisions",
            "read_decision"
        ]
    );
    for kind in CollaborationTool::ALL {
        let tool = ToolCollaboration {
            kind,
            config_path: "/config/builtin_tools.yaml".into(),
        };
        let desc = tool.tool_description();
        assert_eq!(desc.name, kind.name());
        assert_eq!(desc.allow_parallel, kind.is_read_only(), "{}", desc.name);
        let annotations = desc.annotations.as_ref().unwrap();
        assert_eq!(annotations["readOnlyHint"], json!(kind.is_read_only()));
        assert_eq!(annotations["destructiveHint"], json!(false));
        assert_eq!(desc.input_schema["type"], "object");
        assert_eq!(desc.input_schema["additionalProperties"], json!(false));
        assert!(desc.output_schema.as_ref().unwrap().is_object());
        assert_eq!(desc.source.config_path, "/config/builtin_tools.yaml");
        assert!(!desc.experimental);
        assert!(
            desc.description.len() < 600,
            "{} description is too long",
            desc.name
        );
        assert!(tool.tool_depends_on().is_empty());
        assert!(tool.confirm_deny_rules().is_none());
    }
}

#[test]
fn every_view_matches_its_declared_output_schema() {
    let snapshot = fixture();
    let check = |kind: CollaborationTool, output: Value| {
        refact_tool_api::schema_validate::validate(&kind.output_schema(), &output)
            .unwrap_or_else(|errors| panic!("{} output contract: {errors:?}", kind.name()));
    };
    let all_threads = ThreadQuery::parse(&args(json!({}))).unwrap();
    check(
        CollaborationTool::ListThreads,
        to_value(list_threads_view(&snapshot, &all_threads)).unwrap(),
    );
    for target in ["t1", "t2", "t3"] {
        let query = ReadQuery::parse(&args(json!({"thread_id": target}))).unwrap();
        let out = read_thread_view(&snapshot, &me(), &query).unwrap();
        check(CollaborationTool::ReadThread, to_value(out).unwrap());
    }
    for kind in [
        CollaborationTool::AddReaction,
        CollaborationTool::RemoveReaction,
    ] {
        let add = kind == CollaborationTool::AddReaction;
        let emoji = if add { "👍" } else { "🙈" };
        let out = reaction_view(&snapshot, &me(), "r1", emoji, add, false).unwrap();
        check(kind, to_value(out).unwrap());
    }
    let decisions = DecisionQuery::parse(&args(json!({"preview": true}))).unwrap();
    check(
        CollaborationTool::ListDecisions,
        to_value(list_decisions_view(&snapshot, &decisions)).unwrap(),
    );
    for id in ["d1", "d2", "d3"] {
        check(
            CollaborationTool::ReadDecision,
            to_value(read_decision_view(&snapshot, id).unwrap()).unwrap(),
        );
    }
    let proposal = Proposal::parse(&args(json!({
        "message_id": "m1",
        "body": "SECRET-DECISION Use Postgres",
        "supersedes": "d1"
    })))
    .unwrap();
    check(
        CollaborationTool::ProposeDecision,
        to_value(proposed_decision_view(&snapshot, &me(), &proposal).unwrap()).unwrap(),
    );
}

#[test]
fn python_binds_each_tool_under_its_native_name_and_schemas() {
    use refact_lsp::python_tool::catalog_binding::{catalog_with_options, BindOptions};
    let descriptions: Vec<ToolDesc> = CollaborationTool::ALL
        .into_iter()
        .map(|kind| {
            ToolCollaboration {
                kind,
                config_path: String::new(),
            }
            .tool_description()
        })
        .collect();
    let catalog = catalog_with_options(
        &descriptions,
        false,
        BindOptions {
            max_chars: 200_000,
            llm: false,
            engine: false,
        },
    );
    for desc in &descriptions {
        let function = catalog
            .functions
            .iter()
            .find(|function| function.tool_name == desc.name)
            .unwrap_or_else(|| panic!("{} is not bound in Python", desc.name));
        assert_eq!(function.py_name, desc.name);
        assert!(function.is_async);
        assert!(function.output_schema.is_some(), "{}", desc.name);
        assert!(catalog.description.contains(&desc.name), "{}", desc.name);
    }
}

const READS: [&str; 4] = [
    "list_threads",
    "read_thread",
    "list_decisions",
    "read_decision",
];
const WRITES: [&str; 3] = ["add_reaction", "remove_reaction", "propose_decision"];

async fn mode_tool_names(
    gcx: Arc<crate::global_context::GlobalContext>,
    mode: &str,
) -> HashSet<String> {
    crate::tools::tools_list::get_tools_for_mode(gcx, mode, None)
        .await
        .into_iter()
        .map(|tool| tool.tool_description().name)
        .collect()
}

/// Shipped modes reach the tools through their normal catalog and policy: writing modes get all
/// seven, read-only modes only the reads, and restricted roles none.
#[tokio::test]
async fn shipped_modes_expose_collaboration_tools_by_their_write_policy() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(&gcx.config_dir)
        .await
        .unwrap();
    crate::yaml_configs::customization_registry::get_project_registry_for_root(
        gcx.clone(),
        None,
        false,
    )
    .await
    .unwrap();
    for mode in [
        "agent", "solo", "debug", "design", "learn", "review", "shell",
    ] {
        let names = mode_tool_names(gcx.clone(), mode).await;
        for tool in READS.iter().chain(&WRITES) {
            assert!(names.contains(*tool), "{mode} lacks {tool}");
        }
    }
    for mode in ["ask", "brainstorming", "explore", "past_work", "plan"] {
        let names = mode_tool_names(gcx.clone(), mode).await;
        for tool in READS {
            assert!(names.contains(tool), "{mode} lacks {tool}");
        }
        for tool in WRITES {
            assert!(
                !names.contains(tool),
                "read-only {mode} must not expose {tool}"
            );
        }
    }
    for mode in [
        "buddy",
        "configurator",
        "setup",
        "task_agent",
        "task_planner",
    ] {
        let names = mode_tool_names(gcx.clone(), mode).await;
        for tool in READS.iter().chain(&WRITES) {
            assert!(
                !names.contains(*tool),
                "restricted {mode} must not expose {tool}"
            );
        }
    }
}

fn row(id: &str, role: &str, text: &str) -> crate::call_validation::ChatMessage {
    crate::call_validation::ChatMessage {
        message_id: id.into(),
        role: role.into(),
        content: crate::call_validation::ChatContent::SimpleText(text.into()),
        ..Default::default()
    }
}

async fn context(app: AppState, chat_id: &str) -> Arc<AMutex<AtCommandsContext>> {
    Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            app,
            4096,
            20,
            false,
            vec![],
            chat_id.to_string(),
            None,
            "model".to_string(),
            None,
            None,
        )
        .await,
    ))
}

/// Runs one tool the way the chat loop does and returns its structured output, checking that the
/// model-visible text is the same output.
async fn call(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    kind: CollaborationTool,
    call_id: &str,
    value: Value,
) -> Result<Value, String> {
    let mut tool = ToolCollaboration {
        kind,
        config_path: String::new(),
    };
    let (corrections, results) = tool
        .tool_execute(ccx.clone(), &call_id.to_string(), &args(value))
        .await?;
    assert!(!corrections);
    let [ContextEnum::ChatMessage(message)] = results.as_slice() else {
        panic!("{} returned {} results", kind.name(), results.len());
    };
    assert_eq!(message.role, "tool");
    assert_eq!(message.tool_call_id, call_id);
    let output = message.extra[TOOL_OUTPUT_EXTRA_KEY].clone();
    assert_eq!(message.content.content_text_only(), output.to_string());
    refact_tool_api::schema_validate::validate(&kind.output_schema(), &output)
        .unwrap_or_else(|errors| panic!("{} output contract: {errors:?}", kind.name()));
    Ok(output)
}

/// The tools act on their own chat through the real store, as that chat's agent: reads carry
/// bodies only on explicit reads and change nothing, writes are deduplicated per tool call, and
/// a namesake argument cannot redirect them.
#[tokio::test]
async fn tools_round_trip_through_the_collaboration_store_as_the_chat_agent() {
    let root = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx().await;
    *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().to_path_buf()];
    let app = AppState::from_gcx(gcx.clone()).await;
    let chat_id = uuid::Uuid::new_v4().to_string();
    let mut live = crate::chat::types::ChatSession::new(chat_id.clone());
    live.add_message(row("u1", "user", "Retrain on the new dataset"));
    live.add_message(row("a1", "assistant", "Training restarted from fern-27."));
    app.chat
        .sessions
        .write()
        .await
        .insert(chat_id.clone(), Arc::new(AMutex::new(live)));
    let owner = collaboration::http::local_owner();
    let human = collaboration::command(
        &app,
        &chat_id,
        &owner,
        json!({"type": "reply", "request_id": "owner-1", "message_id": "a1", "body": "Which checkpoint are we evaluating?"}),
    )
    .await
    .unwrap();
    let reply_id = human.thread_for_message("a1").unwrap().replies[0]
        .id
        .clone();
    let ccx = context(app.clone(), &chat_id).await;

    let listed = call(&ccx, CollaborationTool::ListThreads, "c-list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["threads"][0]["message_id"], "a1");
    assert_eq!(listed["threads"][0]["replies"], 1);
    assert!(!listed.to_string().contains("checkpoint"), "{listed}");

    let read = call(
        &ccx,
        CollaborationTool::ReadThread,
        "c-read",
        json!({"message_id": "a1"}),
    )
    .await
    .unwrap();
    assert_eq!(
        read["replies"][0]["body"],
        "Which checkpoint are we evaluating?"
    );
    assert_eq!(read["replies"][0]["author"]["id"], owner.id.as_str());
    assert_eq!(
        read["revision"], listed["revision"],
        "reading changes nothing"
    );

    let thumbs = json!({"message_id": reply_id, "emoji": "👀"});
    let added = call(
        &ccx,
        CollaborationTool::AddReaction,
        "c-add",
        thumbs.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            added["reacted"].clone(),
            added["changed"].clone(),
            added["count"].clone()
        ),
        (json!(true), json!(true), json!(1))
    );
    let again = call(
        &ccx,
        CollaborationTool::AddReaction,
        "c-add-2",
        thumbs.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        (again["reacted"].clone(), again["changed"].clone()),
        (json!(true), json!(false))
    );
    let seen_by_owner = collaboration::snapshot(&app, &chat_id, &owner)
        .await
        .unwrap();
    let mine: Vec<&Reaction> = seen_by_owner
        .reactions
        .iter()
        .filter(|reaction| reaction.message_id == reply_id)
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(
        (mine[0].actor.id.as_str(), mine[0].actor.kind.as_str()),
        (chat_id.as_str(), "agent")
    );
    let removed = call(&ccx, CollaborationTool::RemoveReaction, "c-remove", thumbs)
        .await
        .unwrap();
    assert_eq!(
        (
            removed["reacted"].clone(),
            removed["changed"].clone(),
            removed["count"].clone()
        ),
        (json!(false), json!(true), json!(0))
    );

    let proposal = json!({"message_id": "a1", "body": "Evaluate the fern-27 checkpoint.", "sources": [reply_id]});
    let proposed = call(
        &ccx,
        CollaborationTool::ProposeDecision,
        "c-propose",
        proposal.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        (proposed["status"].clone(), proposed["scope"].clone()),
        (json!("proposed"), json!("thread"))
    );
    let replayed = call(
        &ccx,
        CollaborationTool::ProposeDecision,
        "c-propose",
        proposal,
    )
    .await
    .unwrap();
    assert_eq!(
        replayed["decision_id"], proposed["decision_id"],
        "a replayed call is deduplicated"
    );
    let decisions = call(
        &ccx,
        CollaborationTool::ListDecisions,
        "c-decisions",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(decisions["total"], 1);
    assert!(
        !decisions.to_string().contains("fern-27 checkpoint"),
        "{decisions}"
    );
    let decision_id = proposed["decision_id"].as_str().unwrap().to_string();
    let detail = call(
        &ccx,
        CollaborationTool::ReadDecision,
        "c-decision",
        json!({"decision_id": decision_id}),
    )
    .await
    .unwrap();
    assert_eq!(
        detail["decision"]["body"],
        "Evaluate the fern-27 checkpoint."
    );
    assert_eq!(detail["decision"]["author"]["kind"], "agent");
    assert_eq!(detail["decision"]["sources"][0]["kind"], "reply");

    let redirected = call(
        &ccx,
        CollaborationTool::ListThreads,
        "c-other",
        json!({"chat_id": "other"}),
    )
    .await;
    assert!(redirected.unwrap_err().contains("`chat_id`"));
}

/// A context that is not a live chat, or a fork id the runner no longer knows, cannot read or
/// write any chat's collaboration state.
#[tokio::test]
async fn tools_refuse_contexts_that_are_not_live_chats() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = AppState::from_gcx(gcx).await;
    for chat_id in ["", "no-such-chat", "collab-run1-p0-t1"] {
        let ccx = context(app.clone(), chat_id).await;
        for kind in [
            CollaborationTool::ListThreads,
            CollaborationTool::AddReaction,
        ] {
            let value = json!({"message_id": "m1", "emoji": "👍"});
            let value = if kind == CollaborationTool::ListThreads {
                json!({})
            } else {
                value
            };
            assert!(
                call(&ccx, kind, "c1", value).await.is_err(),
                "{chat_id:?} {}",
                kind.name()
            );
        }
    }
}
