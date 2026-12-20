//! Behavioral tests of the collaboration workflows: decisions, collaborative
//! questions and assignment handshakes, including rejected and duplicate
//! commands and per-member inbox delivery.

use serde_json::{json, Value};

use super::super::types::{
    Actor, Agent, Anchor, Approval, Assignment, Decision, Question, Reply, Run, Snapshot, Thread,
    DECISION_ACCEPTED, DECISION_PROPOSED, DECISION_REJECTED, DECISION_SUPERSEDED,
};
use super::ballot::{self, BallotWait, TeamBallot};
use super::*;

const NOW: u64 = 1_700_000_000_000;

fn alice() -> Actor {
    Actor::user("u-alice", "Alice")
}

fn bob() -> Actor {
    Actor::user("u-bob", "Bob")
}

fn carol() -> Actor {
    Actor::user("u-carol", "Carol")
}

fn dave() -> Actor {
    Actor::user("u-dave", "Dave")
}

fn fern() -> Actor {
    Actor::agent("agent-fern", "fern-27")
}

fn reply(id: &str, author: Actor, body: &str) -> Reply {
    Reply {
        id: id.to_string(),
        author,
        body: body.to_string(),
        created_at_ms: NOW - 1_000,
        ..Default::default()
    }
}

/// Chat `chat-1` with members Alice, Bob and Carol, the project agent fern-27
/// and two threads: `t-1` on main message `m-1` (replies `r-1`, `r-2`) and
/// `t-2` on `m-2` (reply `r-3`). Main message `m-3` has no thread.
fn snapshot() -> Snapshot {
    Snapshot {
        chat_id: "chat-1".to_string(),
        revision: 7,
        me: alice(),
        members: vec![alice(), bob(), carol()],
        agents: vec![Agent {
            id: "agent-fern".to_string(),
            name: "fern-27".to_string(),
            kind: "agent".to_string(),
            status: "running".to_string(),
            ..Default::default()
        }],
        threads: vec![
            Thread {
                id: "t-1".to_string(),
                message_id: "m-1".to_string(),
                replies: vec![
                    reply("r-1", alice(), "Switch the eval to the new dataset"),
                    reply("r-2", fern(), "Checkpoint 4 is the latest restart"),
                ],
                ..Default::default()
            },
            Thread {
                id: "t-2".to_string(),
                message_id: "m-2".to_string(),
                replies: vec![reply("r-3", bob(), "Keep the old tokenizer")],
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn run(snap: &mut Snapshot, actor: &Actor, cmd: Value) -> Result<Vec<Delivery>, String> {
    apply_at(snap, actor, &cmd, NOW)
}

#[track_caller]
fn ok(snap: &mut Snapshot, actor: &Actor, cmd: Value) -> Vec<Delivery> {
    match run(snap, actor, cmd) {
        Ok(deliveries) => deliveries,
        Err(err) => panic!("command unexpectedly rejected: {err}"),
    }
}

/// The command must fail with an error mentioning `needle` and leave the
/// snapshot exactly as it was.
#[track_caller]
fn rejected(snap: &mut Snapshot, actor: &Actor, cmd: Value, needle: &str) {
    let before = snap.clone();
    let err = run(snap, actor, cmd).expect_err("command must be rejected");
    assert!(
        err.contains(needle),
        "error {err:?} should mention {needle:?}"
    );
    assert_eq!(
        *snap, before,
        "a rejected command must not change the snapshot"
    );
}

fn recipients(deliveries: &[Delivery]) -> Vec<&str> {
    deliveries
        .iter()
        .map(|(recipient, _)| recipient.as_str())
        .collect()
}

fn propose_cmd(request_id: &str, body: &str, sources: Value, scope: &str) -> Value {
    json!({
        "type": "propose",
        "request_id": request_id,
        "message_id": "m-1",
        "body": body,
        "sources": sources,
        "scope": scope,
    })
}

fn resolve_cmd(decision_id: &str, status: &str) -> Value {
    json!({"type": "resolve", "request_id": "res", "decision_id": decision_id, "status": status})
}

fn question_cmd(request_id: &str, policy: &str, voters: Value) -> Value {
    json!({
        "type": "question",
        "request_id": request_id,
        "message_id": "m-1",
        "body": "Which checkpoint do we evaluate?",
        "options": ["checkpoint 3", "checkpoint 4", "both"],
        "policy": policy,
        "voters": voters,
    })
}

fn vote_cmd(question_id: &str, option: Value) -> Value {
    json!({"type": "vote", "request_id": "v", "question_id": question_id, "option": option})
}

fn assign_cmd(request_id: &str, assignee_id: &str, kind: &str) -> Value {
    json!({
        "type": "assign",
        "request_id": request_id,
        "message_id": "m-1",
        "body": "Review the eval.py change before the restart",
        "assignee_id": assignee_id,
        "kind": kind,
    })
}

fn respond_cmd(assignment_id: &str, status: &str, body: Option<&str>) -> Value {
    json!({
        "type": "respond",
        "request_id": "resp",
        "assignment_id": assignment_id,
        "status": status,
        "body": body,
    })
}

/// Proposes a decision as `actor` and returns its id.
fn propose(snap: &mut Snapshot, actor: &Actor, request_id: &str, scope: &str) -> String {
    ok(
        snap,
        actor,
        propose_cmd(request_id, "Evaluate checkpoint 4", json!(["r-2"]), scope),
    );
    snap.decisions.last().expect("decision recorded").id.clone()
}

fn ask(
    snap: &mut Snapshot,
    actor: &Actor,
    request_id: &str,
    policy: &str,
    voters: Value,
) -> String {
    ok(snap, actor, question_cmd(request_id, policy, voters));
    snap.questions.last().expect("question recorded").id.clone()
}

fn assign(
    snap: &mut Snapshot,
    actor: &Actor,
    request_id: &str,
    assignee: &str,
    kind: &str,
) -> String {
    ok(snap, actor, assign_cmd(request_id, assignee, kind));
    snap.assignments
        .last()
        .expect("assignment recorded")
        .id
        .clone()
}

fn question<'a>(snap: &'a Snapshot, id: &str) -> &'a Question {
    snap.questions
        .iter()
        .find(|q| q.id == id)
        .expect("question exists")
}

fn decision<'a>(snap: &'a Snapshot, id: &str) -> &'a Decision {
    snap.decisions
        .iter()
        .find(|d| d.id == id)
        .expect("decision exists")
}

// ---------------------------------------------------------------- decisions

#[test]
fn propose_records_cited_sources_and_notifies_other_members() {
    let mut snap = snapshot();
    let deliveries = ok(
        &mut snap,
        &fern(),
        json!({
            "type": "propose",
            "request_id": "p-1",
            "message_id": "m-1",
            "body": "  Evaluate checkpoint 4 on the new dataset  ",
            "sources": ["r-1", "r-2", "m-2"],
            "scope": "chat",
            "author": {"id": "u-bob", "name": "Bob", "kind": "user"},
            "status": "accepted",
        }),
    );

    let decision = snap.decisions.last().unwrap();
    assert!(decision.id.starts_with("dec_"));
    assert_eq!(decision.message_id, "m-1");
    assert_eq!(decision.body, "Evaluate checkpoint 4 on the new dataset");
    assert_eq!(decision.sources, vec!["r-1", "r-2", "m-2"]);
    assert_eq!(decision.scope, "chat");
    assert_eq!(
        decision.status, DECISION_PROPOSED,
        "incoming status is ignored"
    );
    assert_eq!(decision.author, fern(), "incoming author is ignored");
    assert_eq!(decision.created_at_ms, NOW);
    assert_eq!(decision.supersedes, None);

    assert_eq!(recipients(&deliveries), vec!["u-alice", "u-bob", "u-carol"]);
    for (_, item) in &deliveries {
        assert_eq!(item.kind, INBOX_DECISION_PROPOSED);
        assert_eq!(item.chat_id, "chat-1");
        assert_eq!(item.message_id, "m-1");
        assert_eq!(item.thread_id.as_deref(), Some("t-1"));
        assert_eq!(item.created_at_ms, NOW);
        assert!(!item.read);
        assert!(item.title.contains("fern-27"), "{}", item.title);
    }
}

#[test]
fn proposer_is_not_notified_and_sources_default_to_the_anchor() {
    let mut snap = snapshot();
    let deliveries = ok(
        &mut snap,
        &alice(),
        json!({
            "type": "propose",
            "request_id": "p-1",
            "message_id": "m-3",
            "body": "Freeze the tokenizer",
            "scope": "project",
        }),
    );
    let decision = snap.decisions.last().unwrap();
    assert_eq!(decision.sources, vec!["m-3"]);
    assert_eq!(recipients(&deliveries), vec!["u-bob", "u-carol"]);
    assert_eq!(deliveries[0].1.thread_id, None, "m-3 has no thread yet");
}

#[test]
fn propose_can_cite_an_existing_decision() {
    let mut snap = snapshot();
    let first = propose(&mut snap, &alice(), "p-1", "thread");
    ok(
        &mut snap,
        &bob(),
        propose_cmd("p-2", "Also log eval loss", json!([first, "r-3"]), "task"),
    );
    assert_eq!(snap.decisions[1].sources, vec![first, "r-3".to_string()]);
    assert_eq!(snap.decisions[1].scope, "task");
}

#[test]
fn propose_rejects_invalid_input_without_changes() {
    let mut snap = snapshot();
    let a = alice();
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!(["r-404"]), "chat"),
        "unknown source r-404",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!(["m-3"]), "chat"),
        "unknown source m-3",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!(["r-1", "r-1"]), "chat"),
        "cited twice",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!(["r-1", ""]), "chat"),
        "empty entries",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!("r-1"), "chat"),
        "list of strings",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!([1]), "chat"),
        "list of strings",
    );
    let many: Vec<String> = (0..=MAX_SOURCES).map(|i| format!("s-{i}")).collect();
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!(many), "chat"),
        "at most",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!(["r-1"]), "galaxy"),
        "unknown decision scope",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "x", json!(["r-1"]), ""),
        "`scope` is required",
    );
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", "   ", json!(["r-1"]), "chat"),
        "`body` is required",
    );
    let long = "x".repeat(MAX_BODY_CHARS + 1);
    rejected(
        &mut snap,
        &a,
        propose_cmd("p", &long, json!(["r-1"]), "chat"),
        "exceeds",
    );
    rejected(
        &mut snap,
        &a,
        json!({"type": "propose", "message_id": "m-1", "body": "x", "scope": "chat"}),
        "`request_id` is required",
    );
    rejected(
        &mut snap,
        &a,
        json!({"type": "propose", "request_id": "p", "message_id": "r-1", "body": "x", "scope": "chat"}),
        "is a thread reply",
    );
    rejected(
        &mut snap,
        &a,
        json!({"type": "propose", "request_id": "p", "body": "x", "scope": "chat"}),
        "`message_id` is required",
    );
    let mut stale = propose_cmd("p", "x", json!(["r-1"]), "chat");
    stale["supersedes"] = json!("dec_missing");
    rejected(&mut snap, &a, stale, "unknown decision dec_missing");
}

#[test]
fn proposal_retries_are_idempotent_and_request_ids_are_per_actor() {
    let mut snap = snapshot();
    let cmd = propose_cmd("p-1", "Evaluate checkpoint 4", json!(["r-2"]), "chat");
    assert_eq!(ok(&mut snap, &alice(), cmd.clone()).len(), 2);
    let after_first = snap.clone();

    let replay = ok(&mut snap, &alice(), cmd.clone());
    assert!(replay.is_empty(), "a retried request delivers nothing new");
    assert_eq!(snap, after_first, "a retried request changes nothing");

    rejected(
        &mut snap,
        &alice(),
        propose_cmd(
            "p-1",
            "Evaluate checkpoint 3 instead",
            json!(["r-2"]),
            "chat",
        ),
        "already used",
    );

    ok(&mut snap, &bob(), cmd.clone());
    assert_eq!(
        snap.decisions.len(),
        2,
        "the same request id of another member is independent"
    );
    assert_ne!(snap.decisions[0].id, snap.decisions[1].id);

    // A retry after the proposal was ratified is still a no-op.
    let first = snap.decisions[0].id.clone();
    ok(&mut snap, &bob(), resolve_cmd(&first, DECISION_ACCEPTED));
    let ratified = snap.clone();
    assert!(ok(&mut snap, &alice(), cmd).is_empty());
    assert_eq!(snap, ratified);
}

#[test]
fn only_people_ratify_decisions() {
    let mut snap = snapshot();
    let by_agent = propose(&mut snap, &fern(), "p-1", "chat");
    rejected(
        &mut snap,
        &fern(),
        resolve_cmd(&by_agent, DECISION_ACCEPTED),
        "only people",
    );
    rejected(
        &mut snap,
        &fern(),
        resolve_cmd(&by_agent, DECISION_REJECTED),
        "only people",
    );

    let deliveries = ok(
        &mut snap,
        &alice(),
        resolve_cmd(&by_agent, DECISION_ACCEPTED),
    );
    assert_eq!(decision(&snap, &by_agent).status, DECISION_ACCEPTED);
    assert!(
        deliveries.is_empty(),
        "agents have no inbox; {deliveries:?}"
    );

    let by_bob = propose(&mut snap, &bob(), "p-2", "thread");
    let deliveries = ok(&mut snap, &carol(), resolve_cmd(&by_bob, DECISION_REJECTED));
    assert_eq!(decision(&snap, &by_bob).status, DECISION_REJECTED);
    assert_eq!(recipients(&deliveries), vec!["u-bob"]);
    assert_eq!(deliveries[0].1.kind, INBOX_DECISION_RESOLVED);
    assert!(
        deliveries[0].1.title.contains("Carol rejected"),
        "{}",
        deliveries[0].1.title
    );
}

#[test]
fn self_ratification_is_allowed_but_does_not_notify_the_author() {
    let mut snap = snapshot();
    let id = propose(&mut snap, &alice(), "p-1", "chat");
    assert!(ok(&mut snap, &alice(), resolve_cmd(&id, DECISION_ACCEPTED)).is_empty());
    assert_eq!(decision(&snap, &id).status, DECISION_ACCEPTED);
}

#[test]
fn decision_transitions_are_enforced() {
    let mut snap = snapshot();
    let a = alice();
    let id = propose(&mut snap, &bob(), "p-1", "chat");
    rejected(
        &mut snap,
        &a,
        resolve_cmd(&id, DECISION_SUPERSEDED),
        "cannot become superseded",
    );
    rejected(
        &mut snap,
        &a,
        resolve_cmd(&id, DECISION_PROPOSED),
        "unknown decision status",
    );
    rejected(
        &mut snap,
        &a,
        resolve_cmd(&id, "approved"),
        "unknown decision status",
    );
    rejected(
        &mut snap,
        &a,
        resolve_cmd("dec_missing", DECISION_ACCEPTED),
        "unknown decision",
    );

    ok(&mut snap, &a, resolve_cmd(&id, DECISION_ACCEPTED));
    rejected(
        &mut snap,
        &a,
        resolve_cmd(&id, DECISION_ACCEPTED),
        "is accepted",
    );
    rejected(
        &mut snap,
        &a,
        resolve_cmd(&id, DECISION_REJECTED),
        "is accepted",
    );
    ok(&mut snap, &a, resolve_cmd(&id, DECISION_SUPERSEDED));
    assert_eq!(decision(&snap, &id).status, DECISION_SUPERSEDED);
    rejected(
        &mut snap,
        &a,
        resolve_cmd(&id, DECISION_ACCEPTED),
        "is superseded",
    );

    let other = propose(&mut snap, &bob(), "p-2", "chat");
    ok(&mut snap, &a, resolve_cmd(&other, DECISION_REJECTED));
    rejected(
        &mut snap,
        &a,
        resolve_cmd(&other, DECISION_ACCEPTED),
        "is rejected",
    );

    assert!(decision_transition_allowed(
        DECISION_PROPOSED,
        DECISION_ACCEPTED
    ));
    assert!(!decision_transition_allowed(
        DECISION_REJECTED,
        DECISION_PROPOSED
    ));
}

#[test]
fn accepting_a_replacement_supersedes_the_old_decision_atomically() {
    let mut snap = snapshot();
    let old = propose(&mut snap, &bob(), "p-1", "thread");
    ok(&mut snap, &alice(), resolve_cmd(&old, DECISION_ACCEPTED));

    let mut cmd = propose_cmd(
        "p-2",
        "Evaluate checkpoints 4 and 5",
        json!(["r-1"]),
        "chat",
    );
    cmd["supersedes"] = json!(old);
    ok(&mut snap, &carol(), cmd);
    let replacement = snap.decisions.last().unwrap().id.clone();
    assert_eq!(
        decision(&snap, &replacement).supersedes.as_deref(),
        Some(old.as_str())
    );
    assert_eq!(
        decision(&snap, &old).status,
        DECISION_ACCEPTED,
        "proposing alone changes nothing"
    );

    let deliveries = ok(
        &mut snap,
        &alice(),
        resolve_cmd(&replacement, DECISION_ACCEPTED),
    );
    assert_eq!(decision(&snap, &replacement).status, DECISION_ACCEPTED);
    assert_eq!(decision(&snap, &old).status, DECISION_SUPERSEDED);
    assert_eq!(
        decision(&snap, &old).sources,
        vec!["r-2"],
        "original sources are preserved"
    );
    assert_eq!(recipients(&deliveries), vec!["u-carol", "u-bob"]);
    assert!(deliveries
        .iter()
        .all(|(_, item)| item.kind == INBOX_DECISION_RESOLVED));
    assert!(
        deliveries[1].1.title.contains("superseded"),
        "{}",
        deliveries[1].1.title
    );
}

#[test]
fn superseding_rejects_unratified_or_stale_targets_and_agent_scope_widening() {
    let mut snap = snapshot();
    let pending = propose(&mut snap, &bob(), "p-1", "chat");
    let mut cmd = propose_cmd("p-2", "Replace it", json!(["r-1"]), "chat");
    cmd["supersedes"] = json!(pending);
    rejected(&mut snap, &alice(), cmd, "only an accepted decision");

    let ratified = propose(&mut snap, &bob(), "p-3", "chat");
    ok(
        &mut snap,
        &alice(),
        resolve_cmd(&ratified, DECISION_ACCEPTED),
    );

    let mut widen = propose_cmd("p-4", "Apply everywhere", json!(["r-1"]), "project");
    widen["supersedes"] = json!(ratified);
    rejected(&mut snap, &fern(), widen.clone(), "cannot widen");
    ok(&mut snap, &alice(), widen);
    let by_person = snap.decisions.last().unwrap().id.clone();

    let mut narrow = propose_cmd("p-5", "Narrow it to this thread", json!(["r-2"]), "thread");
    narrow["supersedes"] = json!(ratified);
    ok(&mut snap, &fern(), narrow);
    let by_agent = snap.decisions.last().unwrap().id.clone();

    ok(
        &mut snap,
        &bob(),
        resolve_cmd(&by_person, DECISION_ACCEPTED),
    );
    assert_eq!(decision(&snap, &ratified).status, DECISION_SUPERSEDED);
    rejected(
        &mut snap,
        &bob(),
        resolve_cmd(&by_agent, DECISION_ACCEPTED),
        "stale",
    );
    ok(&mut snap, &bob(), resolve_cmd(&by_agent, DECISION_REJECTED));
    assert_eq!(scope_rank("thread"), Some(0));
    assert_eq!(scope_rank("project"), Some(3));
    assert_eq!(scope_rank("org"), None);
}

// ---------------------------------------------------------------- questions

#[test]
fn question_freezes_voters_and_notifies_them() {
    let mut snap = snapshot();
    let deliveries = ok(
        &mut snap,
        &alice(),
        question_cmd("q-1", POLICY_MAJORITY, json!(null)),
    );
    let q = snap.questions.last().unwrap().clone();
    assert!(q.id.starts_with("q_"));
    assert_eq!(
        q.voters,
        vec!["u-alice", "u-bob", "u-carol"],
        "defaults to the user members"
    );
    assert_eq!(q.status, QUESTION_OPEN);
    assert_eq!(q.result, None);
    assert!(q.votes.is_empty());
    assert_eq!(q.options, vec!["checkpoint 3", "checkpoint 4", "both"]);
    assert_eq!(
        recipients(&deliveries),
        vec!["u-bob", "u-carol"],
        "the asker is not notified"
    );
    assert!(deliveries
        .iter()
        .all(|(_, item)| item.kind == INBOX_QUESTION));

    // A member added later is not part of the frozen voter set.
    snap.members.push(dave());
    rejected(
        &mut snap,
        &dave(),
        vote_cmd(&q.id, json!(0)),
        "not an eligible voter",
    );

    let explicit = ok(
        &mut snap,
        &fern(),
        question_cmd("q-2", POLICY_FIRST, json!(["u-carol", "u-dave"])),
    );
    assert_eq!(
        snap.questions.last().unwrap().voters,
        vec!["u-carol", "u-dave"]
    );
    assert_eq!(
        recipients(&explicit),
        vec!["u-carol", "u-dave"],
        "agents can ask people"
    );
}

#[test]
fn question_retries_are_idempotent() {
    let mut snap = snapshot();
    let cmd = question_cmd("q-1", POLICY_MAJORITY, json!(["u-bob", "u-carol"]));
    ok(&mut snap, &alice(), cmd.clone());
    let after = snap.clone();
    assert!(ok(&mut snap, &alice(), cmd).is_empty());
    assert_eq!(snap, after);
    rejected(
        &mut snap,
        &alice(),
        question_cmd("q-1", POLICY_UNANIMOUS, json!(["u-bob"])),
        "already used",
    );
}

#[test]
fn question_rejects_invalid_input_without_changes() {
    let mut snap = snapshot();
    let a = alice();
    let mut few = question_cmd("q", POLICY_MAJORITY, json!(null));
    few["options"] = json!(["only"]);
    rejected(&mut snap, &a, few, "2 to 20 options");
    let mut many = question_cmd("q", POLICY_MAJORITY, json!(null));
    many["options"] = json!((0..=MAX_OPTIONS)
        .map(|i| format!("o{i}"))
        .collect::<Vec<_>>());
    rejected(&mut snap, &a, many, "2 to 20 options");
    let mut dup = question_cmd("q", POLICY_MAJORITY, json!(null));
    dup["options"] = json!(["Yes", "yes"]);
    rejected(&mut snap, &a, dup, "listed twice");
    let mut blank = question_cmd("q", POLICY_MAJORITY, json!(null));
    blank["options"] = json!(["Yes", " "]);
    rejected(&mut snap, &a, blank, "empty entries");
    let mut long = question_cmd("q", POLICY_MAJORITY, json!(null));
    long["options"] = json!(["Yes", "n".repeat(MAX_OPTION_CHARS + 1)]);
    rejected(&mut snap, &a, long, "exceeds");
    rejected(
        &mut snap,
        &a,
        question_cmd("q", "plurality", json!(null)),
        "unknown voting policy",
    );
    rejected(
        &mut snap,
        &a,
        question_cmd("q", POLICY_MAJORITY, json!(["agent-fern"])),
        "cannot vote",
    );
    rejected(
        &mut snap,
        &a,
        question_cmd("q", POLICY_MAJORITY, json!(["u-dave"])),
        "not a member",
    );
    rejected(
        &mut snap,
        &a,
        question_cmd("q", POLICY_MAJORITY, json!(["u-bob", "u-bob"])),
        "listed twice",
    );
    rejected(
        &mut snap,
        &a,
        question_cmd("q", POLICY_ASSIGNED, json!(null)),
        "exactly one voter",
    );
    let two = json!(["u-bob", "u-carol"]);
    rejected(
        &mut snap,
        &a,
        question_cmd("q", POLICY_ASSIGNED, two),
        "exactly one voter",
    );
    let mut on_reply = question_cmd("q", POLICY_MAJORITY, json!(null));
    on_reply["message_id"] = json!("r-3");
    rejected(&mut snap, &a, on_reply, "is a thread reply");

    let mut empty = snapshot();
    empty.members = vec![];
    rejected(
        &mut empty,
        &fern(),
        question_cmd("q", POLICY_MAJORITY, json!(null)),
        "no eligible voters",
    );
}

#[test]
fn first_policy_takes_the_first_eligible_vote() {
    let mut snap = snapshot();
    let id = ask(&mut snap, &alice(), "q-1", POLICY_FIRST, json!(null));
    let deliveries = ok(&mut snap, &bob(), vote_cmd(&id, json!(1)));
    let q = question(&snap, &id);
    assert_eq!(q.status, QUESTION_RESOLVED);
    assert_eq!(q.result, Some(1));
    assert_eq!(q.votes.get("u-bob"), Some(&1));
    assert_eq!(recipients(&deliveries), vec!["u-alice", "u-carol"]);
    assert!(deliveries
        .iter()
        .all(|(_, item)| item.kind == INBOX_QUESTION_RESOLVED));
    assert!(
        deliveries[0].1.title.contains("checkpoint 4"),
        "{}",
        deliveries[0].1.title
    );

    rejected(
        &mut snap,
        &carol(),
        vote_cmd(&id, json!(0)),
        "already resolved",
    );
    rejected(
        &mut snap,
        &bob(),
        vote_cmd(&id, json!(0)),
        "already resolved",
    );
}

#[test]
fn assigned_policy_only_counts_the_assigned_voter() {
    let mut snap = snapshot();
    let id = ask(
        &mut snap,
        &alice(),
        "q-1",
        POLICY_ASSIGNED,
        json!(["u-carol"]),
    );
    rejected(
        &mut snap,
        &bob(),
        vote_cmd(&id, json!(0)),
        "not an eligible voter",
    );
    rejected(
        &mut snap,
        &alice(),
        vote_cmd(&id, json!(0)),
        "not an eligible voter",
    );
    ok(&mut snap, &carol(), vote_cmd(&id, json!(2)));
    let q = question(&snap, &id);
    assert_eq!((q.status.as_str(), q.result), (QUESTION_RESOLVED, Some(2)));
}

#[test]
fn majority_policy_needs_a_strict_majority_of_frozen_voters() {
    let mut snap = snapshot();
    let id = ask(&mut snap, &alice(), "q-1", POLICY_MAJORITY, json!(null));
    assert!(ok(&mut snap, &alice(), vote_cmd(&id, json!(0))).is_empty());
    assert!(ok(&mut snap, &bob(), vote_cmd(&id, json!(1))).is_empty());
    assert_eq!(question(&snap, &id).status, QUESTION_OPEN);
    let deliveries = ok(&mut snap, &carol(), vote_cmd(&id, json!(1)));
    let q = question(&snap, &id);
    assert_eq!((q.status.as_str(), q.result), (QUESTION_RESOLVED, Some(1)));
    assert_eq!(recipients(&deliveries), vec!["u-alice", "u-bob"]);
    rejected(
        &mut snap,
        &alice(),
        vote_cmd(&id, json!(1)),
        "already resolved",
    );
}

#[test]
fn majority_tie_is_explicit_and_can_be_broken() {
    let mut snap = snapshot();
    snap.members.push(dave());
    let id = ask(&mut snap, &alice(), "q-1", POLICY_MAJORITY, json!(null));
    ok(&mut snap, &alice(), vote_cmd(&id, json!(0)));
    ok(&mut snap, &bob(), vote_cmd(&id, json!(0)));
    ok(&mut snap, &carol(), vote_cmd(&id, json!(1)));
    let deliveries = ok(&mut snap, &dave(), vote_cmd(&id, json!(1)));
    let q = question(&snap, &id);
    assert_eq!((q.status.as_str(), q.result), (QUESTION_TIE, None));
    assert_eq!(recipients(&deliveries), vec!["u-alice", "u-bob", "u-carol"]);
    assert!(
        deliveries[0].1.title.contains("tied"),
        "{}",
        deliveries[0].1.title
    );

    ok(&mut snap, &dave(), vote_cmd(&id, json!(0)));
    let q = question(&snap, &id);
    assert_eq!((q.status.as_str(), q.result), (QUESTION_RESOLVED, Some(0)));
}

#[test]
fn majority_without_a_majority_is_a_disagreement() {
    let mut snap = snapshot();
    snap.members.push(dave());
    let id = ask(&mut snap, &alice(), "q-1", POLICY_MAJORITY, json!(null));
    ok(&mut snap, &alice(), vote_cmd(&id, json!(0)));
    ok(&mut snap, &bob(), vote_cmd(&id, json!(0)));
    ok(&mut snap, &carol(), vote_cmd(&id, json!(1)));
    ok(&mut snap, &dave(), vote_cmd(&id, json!(2)));
    let q = question(&snap, &id);
    assert_eq!((q.status.as_str(), q.result), (QUESTION_DISAGREEMENT, None));
}

#[test]
fn unanimous_policy_reports_disagreement_until_everyone_agrees() {
    let mut snap = snapshot();
    let id = ask(&mut snap, &alice(), "q-1", POLICY_UNANIMOUS, json!(null));
    ok(&mut snap, &alice(), vote_cmd(&id, json!(2)));
    assert_eq!(question(&snap, &id).status, QUESTION_OPEN);
    let deliveries = ok(&mut snap, &bob(), vote_cmd(&id, json!(1)));
    assert_eq!(question(&snap, &id).status, QUESTION_DISAGREEMENT);
    assert_eq!(recipients(&deliveries), vec!["u-alice", "u-carol"]);
    ok(&mut snap, &bob(), vote_cmd(&id, json!(2)));
    assert_eq!(
        question(&snap, &id).status,
        QUESTION_OPEN,
        "a changed vote clears the disagreement"
    );
    ok(&mut snap, &carol(), vote_cmd(&id, json!(2)));
    let q = question(&snap, &id);
    assert_eq!((q.status.as_str(), q.result), (QUESTION_RESOLVED, Some(2)));
}

#[test]
fn advisory_votes_never_decide() {
    let mut snap = snapshot();
    let id = ask(
        &mut snap,
        &alice(),
        "q-1",
        POLICY_ADVISORY,
        json!(["u-bob", "u-carol"]),
    );
    ok(&mut snap, &bob(), vote_cmd(&id, json!(1)));
    let q = question(&snap, &id);
    assert_eq!((q.status.as_str(), q.result), (QUESTION_OPEN, None));
    let deliveries = ok(&mut snap, &carol(), vote_cmd(&id, json!(1)));
    let q = question(&snap, &id);
    assert_eq!(
        (q.status.as_str(), q.result),
        (QUESTION_CLOSED, None),
        "advisory never sets a result"
    );
    assert_eq!(recipients(&deliveries), vec!["u-alice", "u-bob"]);
    rejected(&mut snap, &bob(), vote_cmd(&id, json!(0)), "already closed");
}

#[test]
fn votes_are_validated_per_member() {
    let mut snap = snapshot();
    let id = ask(
        &mut snap,
        &alice(),
        "q-1",
        POLICY_MAJORITY,
        json!(["u-alice", "u-bob"]),
    );
    rejected(&mut snap, &bob(), vote_cmd(&id, json!(3)), "out of range");
    rejected(
        &mut snap,
        &bob(),
        vote_cmd(&id, json!(-1)),
        "non-negative integer",
    );
    rejected(
        &mut snap,
        &bob(),
        vote_cmd(&id, json!(1.5)),
        "non-negative integer",
    );
    rejected(
        &mut snap,
        &bob(),
        vote_cmd(&id, json!("1")),
        "non-negative integer",
    );
    let missing = json!({"type": "vote", "request_id": "v", "question_id": id});
    rejected(&mut snap, &bob(), missing, "`option` is required");
    rejected(
        &mut snap,
        &bob(),
        vote_cmd("q_missing", json!(0)),
        "unknown question",
    );
    rejected(
        &mut snap,
        &carol(),
        vote_cmd(&id, json!(0)),
        "not an eligible voter",
    );
    rejected(
        &mut snap,
        &fern(),
        vote_cmd(&id, json!(0)),
        "not an eligible voter",
    );
    // An agent cannot vote by borrowing a voter's id.
    let impostor = Actor::agent("u-bob", "Bob");
    rejected(
        &mut snap,
        &impostor,
        vote_cmd(&id, json!(0)),
        "not an eligible voter",
    );

    ok(&mut snap, &bob(), vote_cmd(&id, json!(0)));
    let after = snap.clone();
    assert!(
        ok(&mut snap, &bob(), vote_cmd(&id, json!(0))).is_empty(),
        "repeating a vote is a no-op"
    );
    assert_eq!(snap, after);
    ok(&mut snap, &bob(), vote_cmd(&id, json!(2)));
    assert_eq!(
        question(&snap, &id).votes.get("u-bob"),
        Some(&2),
        "one ballot per member"
    );
    assert_eq!(question(&snap, &id).votes.len(), 1);
}

#[test]
fn votes_never_touch_runs_or_tool_approvals() {
    let mut snap = snapshot();
    snap.runs.push(Run {
        id: "run-1".to_string(),
        thread_id: "t-1".to_string(),
        question_id: "r-1".to_string(),
        requester_id: "u-alice".to_string(),
        status: "waiting".to_string(),
        approval: Some(Approval {
            id: "appr-1".to_string(),
            text: "Run rm -rf build/".to_string(),
            owner_id: "u-alice".to_string(),
            can_take_over: false,
        }),
        ..Default::default()
    });
    let runs = snap.runs.clone();
    let id = ask(&mut snap, &alice(), "q-1", POLICY_FIRST, json!(null));
    let mut vote = vote_cmd(&id, json!(0));
    vote["run_id"] = json!("run-1");
    vote["approval_id"] = json!("appr-1");
    ok(&mut snap, &bob(), vote);
    assert_eq!(snap.runs, runs, "a resolved vote is not an approval");
    let approve =
        json!({"type": "approve", "request_id": "a", "run_id": "run-1", "approval_id": "appr-1"});
    rejected(&mut snap, &bob(), approve, "not a workflow command");
}

#[test]
fn question_outcome_ignores_stray_ballots() {
    let q = Question {
        policy: POLICY_MAJORITY.to_string(),
        options: vec!["a".to_string(), "b".to_string()],
        voters: vec!["u-alice".to_string()],
        votes: [("u-mallory".to_string(), 1), ("u-alice".to_string(), 7)]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    assert_eq!(question_outcome(&q), (QUESTION_OPEN, None));
}

// -------------------------------------------------------------- assignments

#[test]
fn assigning_a_member_records_a_pending_request_and_notifies_only_them() {
    let mut snap = snapshot();
    let mut cmd = assign_cmd("a-1", "u-bob", ASSIGNMENT_KIND_REVIEW);
    cmd["assignee"] = json!({"id": "u-bob", "name": "Mallory", "kind": "agent"});
    cmd["status"] = json!("done");
    let deliveries = ok(&mut snap, &alice(), cmd);
    let assignment = snap.assignments.last().unwrap();
    assert!(assignment.id.starts_with("asg_"));
    assert_eq!(
        assignment.assignee,
        bob(),
        "the assignee comes from the roster"
    );
    assert_eq!(assignment.author, alice());
    assert_eq!(assignment.kind, ASSIGNMENT_KIND_REVIEW);
    assert_eq!(assignment.status, ASSIGNMENT_PENDING);
    assert_eq!(assignment.reply, None);
    assert_eq!(assignment.message_id, "m-1");
    assert_eq!(recipients(&deliveries), vec!["u-bob"]);
    let item = &deliveries[0].1;
    assert_eq!(
        item.kind, ASSIGNMENT_KIND_REVIEW,
        "inbox kind is the assignment kind"
    );
    assert_eq!(item.thread_id.as_deref(), Some("t-1"));
    assert!(
        item.title.contains("Alice requested your review"),
        "{}",
        item.title
    );

    let blocker = ok(
        &mut snap,
        &fern(),
        assign_cmd("a-2", "u-carol", ASSIGNMENT_KIND_BLOCKER),
    );
    assert_eq!(blocker[0].1.kind, ASSIGNMENT_KIND_BLOCKER);
    assert!(
        blocker[0].1.title.starts_with("Blocker from fern-27"),
        "{}",
        blocker[0].1.title
    );
}

#[test]
fn assigning_an_agent_appends_a_record_for_dispatch_without_inbox() {
    let mut snap = snapshot();
    let cmd = assign_cmd("a-1", "agent-fern", ASSIGNMENT_KIND_HANDOFF);
    let deliveries = ok(&mut snap, &alice(), cmd);
    assert!(
        deliveries.is_empty(),
        "agents are reached by the directory, not the inbox"
    );
    let assignment = snap.assignments.last().unwrap();
    assert_eq!(assignment.assignee, fern());
    assert!(assignment.assignee.is_agent());
    assert_eq!(assignment.status, ASSIGNMENT_PENDING);
}

#[test]
fn assignment_retries_are_idempotent() {
    let mut snap = snapshot();
    let cmd = assign_cmd("a-1", "u-bob", ASSIGNMENT_KIND_REQUEST);
    ok(&mut snap, &alice(), cmd.clone());
    let after = snap.clone();
    assert!(ok(&mut snap, &alice(), cmd).is_empty());
    assert_eq!(snap, after);
    let changed = assign_cmd("a-1", "u-carol", ASSIGNMENT_KIND_REQUEST);
    rejected(&mut snap, &alice(), changed, "already used");
}

#[test]
fn assign_rejects_invalid_input_without_changes() {
    let mut snap = snapshot();
    let a = alice();
    rejected(
        &mut snap,
        &a,
        assign_cmd("a", "u-alice", ASSIGNMENT_KIND_REVIEW),
        "yourself",
    );
    rejected(
        &mut snap,
        &a,
        assign_cmd("a", "u-dave", ASSIGNMENT_KIND_REVIEW),
        "unknown assignee u-dave",
    );
    rejected(
        &mut snap,
        &a,
        assign_cmd("a", "agent-ghost", ASSIGNMENT_KIND_REVIEW),
        "unknown assignee",
    );
    rejected(
        &mut snap,
        &a,
        assign_cmd("a", "u-bob", "order"),
        "unknown assignment kind",
    );
    rejected(
        &mut snap,
        &fern(),
        assign_cmd("a", "agent-fern", ASSIGNMENT_KIND_REVIEW),
        "yourself",
    );
    let mut on_reply = assign_cmd("a", "u-bob", ASSIGNMENT_KIND_REVIEW);
    on_reply["message_id"] = json!("r-1");
    rejected(&mut snap, &a, on_reply, "is a thread reply");
    let mut blank = assign_cmd("a", "u-bob", ASSIGNMENT_KIND_REVIEW);
    blank["body"] = json!("");
    rejected(&mut snap, &a, blank, "`body` is required");
    let mut no_assignee = assign_cmd("a", "u-bob", ASSIGNMENT_KIND_REVIEW);
    no_assignee.as_object_mut().unwrap().remove("assignee_id");
    rejected(&mut snap, &a, no_assignee, "`assignee_id` is required");
}

#[test]
fn human_assignment_handshake_reaches_done() {
    let mut snap = snapshot();
    let id = assign(
        &mut snap,
        &alice(),
        "a-1",
        "u-bob",
        ASSIGNMENT_KIND_ASSIGNMENT,
    );

    rejected(
        &mut snap,
        &alice(),
        respond_cmd(&id, ASSIGNMENT_ACCEPTED, None),
        "only Bob",
    );
    rejected(
        &mut snap,
        &carol(),
        respond_cmd(&id, ASSIGNMENT_ACCEPTED, None),
        "only Bob",
    );
    rejected(
        &mut snap,
        &bob(),
        respond_cmd(&id, ASSIGNMENT_DONE, None),
        "cannot become done",
    );
    rejected(
        &mut snap,
        &bob(),
        respond_cmd(&id, ASSIGNMENT_PENDING, None),
        "unknown response",
    );
    let missing = respond_cmd("asg_missing", ASSIGNMENT_ACCEPTED, None);
    rejected(&mut snap, &bob(), missing, "unknown assignment");

    let accepted = ok(
        &mut snap,
        &bob(),
        respond_cmd(&id, ASSIGNMENT_ACCEPTED, None),
    );
    assert_eq!(snap.assignments[0].status, ASSIGNMENT_ACCEPTED);
    assert_eq!(recipients(&accepted), vec!["u-alice"]);
    assert_eq!(accepted[0].1.kind, INBOX_ASSIGNMENT_RESPONSE);
    let title = &accepted[0].1.title;
    assert!(title.contains("Bob accepted your assignment"), "{title}");
    rejected(
        &mut snap,
        &bob(),
        respond_cmd(&id, ASSIGNMENT_ACCEPTED, None),
        "cannot become accepted",
    );

    let done = ok(
        &mut snap,
        &bob(),
        respond_cmd(&id, ASSIGNMENT_DONE, Some("Landed in eval.py")),
    );
    assert_eq!(snap.assignments[0].status, ASSIGNMENT_DONE);
    assert_eq!(
        snap.assignments[0].reply.as_deref(),
        Some("Landed in eval.py")
    );
    assert_ne!(
        done[0].1.id, accepted[0].1.id,
        "each response is its own inbox item"
    );
    for status in [
        ASSIGNMENT_ACCEPTED,
        ASSIGNMENT_DECLINED,
        ASSIGNMENT_REPLIED,
        ASSIGNMENT_DONE,
    ] {
        rejected(
            &mut snap,
            &bob(),
            respond_cmd(&id, status, Some("again")),
            "is done",
        );
    }
}

#[test]
fn declined_is_terminal_and_replies_need_a_body() {
    let mut snap = snapshot();
    let declined = assign(
        &mut snap,
        &alice(),
        "a-1",
        "u-bob",
        ASSIGNMENT_KIND_CHALLENGE,
    );
    ok(
        &mut snap,
        &bob(),
        respond_cmd(&declined, ASSIGNMENT_DECLINED, Some("Out of scope")),
    );
    assert_eq!(snap.assignments[0].reply.as_deref(), Some("Out of scope"));
    rejected(
        &mut snap,
        &bob(),
        respond_cmd(&declined, ASSIGNMENT_ACCEPTED, None),
        "is declined",
    );

    let request = assign(
        &mut snap,
        &alice(),
        "a-2",
        "u-carol",
        ASSIGNMENT_KIND_REQUEST,
    );
    rejected(
        &mut snap,
        &carol(),
        respond_cmd(&request, ASSIGNMENT_REPLIED, None),
        "needs a `body`",
    );
    let blank = respond_cmd(&request, ASSIGNMENT_REPLIED, Some("  "));
    rejected(&mut snap, &carol(), blank, "needs a `body`");
    let first = ok(
        &mut snap,
        &carol(),
        respond_cmd(&request, ASSIGNMENT_REPLIED, Some("Checkpoint 4")),
    );
    let again = respond_cmd(&request, ASSIGNMENT_REPLIED, Some("Checkpoint 5 actually"));
    let second = ok(&mut snap, &carol(), again);
    assert_eq!(snap.assignments[1].status, ASSIGNMENT_REPLIED);
    assert_eq!(
        snap.assignments[1].reply.as_deref(),
        Some("Checkpoint 5 actually")
    );
    assert_ne!(
        first[0].1.id, second[0].1.id,
        "a follow-up reply is a new inbox item"
    );
    ok(
        &mut snap,
        &carol(),
        respond_cmd(&request, ASSIGNMENT_DONE, None),
    );
    assert_eq!(
        snap.assignments[1].reply.as_deref(),
        Some("Checkpoint 5 actually"),
        "done keeps the reply"
    );
}

#[test]
fn agent_assignee_handshake_notifies_the_human_author() {
    let mut snap = snapshot();
    let id = assign(
        &mut snap,
        &alice(),
        "a-1",
        "agent-fern",
        ASSIGNMENT_KIND_REVIEW,
    );
    // A person cannot answer for the agent, even with the agent's id.
    let impostor = Actor::user("agent-fern", "fern-27");
    rejected(
        &mut snap,
        &impostor,
        respond_cmd(&id, ASSIGNMENT_ACCEPTED, None),
        "only fern-27",
    );
    let accepted = ok(
        &mut snap,
        &fern(),
        respond_cmd(&id, ASSIGNMENT_ACCEPTED, None),
    );
    assert_eq!(recipients(&accepted), vec!["u-alice"]);
    let reply = respond_cmd(&id, ASSIGNMENT_REPLIED, Some("LGTM, one nit in eval.py"));
    let replied = ok(&mut snap, &fern(), reply);
    assert_eq!(snap.assignments[0].status, ASSIGNMENT_REPLIED);
    let title = &replied[0].1.title;
    assert!(title.contains("fern-27 replied to your review"), "{title}");
    ok(&mut snap, &fern(), respond_cmd(&id, ASSIGNMENT_DONE, None));

    // A person answering an agent's request produces no inbox item: agents
    // have no inbox.
    let from_agent = assign(&mut snap, &fern(), "a-2", "u-bob", ASSIGNMENT_KIND_REQUEST);
    let answer = respond_cmd(&from_agent, ASSIGNMENT_REPLIED, Some("Yes"));
    assert!(ok(&mut snap, &bob(), answer).is_empty());
    assert_eq!(snap.assignments[1].reply.as_deref(), Some("Yes"));
}

#[test]
fn assignment_transition_table_matches_the_contract() {
    let allowed = [
        (ASSIGNMENT_PENDING, ASSIGNMENT_ACCEPTED),
        (ASSIGNMENT_PENDING, ASSIGNMENT_DECLINED),
        (ASSIGNMENT_PENDING, ASSIGNMENT_REPLIED),
        (ASSIGNMENT_ACCEPTED, ASSIGNMENT_DONE),
        (ASSIGNMENT_ACCEPTED, ASSIGNMENT_REPLIED),
        (ASSIGNMENT_REPLIED, ASSIGNMENT_DONE),
        (ASSIGNMENT_REPLIED, ASSIGNMENT_REPLIED),
    ];
    let statuses = [
        ASSIGNMENT_PENDING,
        ASSIGNMENT_ACCEPTED,
        ASSIGNMENT_DECLINED,
        ASSIGNMENT_DONE,
        ASSIGNMENT_REPLIED,
    ];
    for from in statuses {
        for to in statuses {
            let expected = allowed.contains(&(from, to));
            assert_eq!(
                assignment_transition_allowed(from, to),
                expected,
                "{from} -> {to}"
            );
        }
    }
}

// ------------------------------------------------------------------ general

#[test]
fn non_workflow_commands_and_bad_actors_are_rejected() {
    let mut snap = snapshot();
    let a = alice();
    let reply = json!({"type": "reply", "message_id": "m-1", "body": "hi"});
    rejected(&mut snap, &a, reply, "not a workflow command");
    rejected(
        &mut snap,
        &a,
        json!({"type": "cancel_run", "run_id": "run-1"}),
        "not a workflow command",
    );
    rejected(&mut snap, &a, json!({"message_id": "m-1"}), "string `type`");
    rejected(&mut snap, &a, json!({"type": 3}), "string `type`");
    let anonymous = Actor::user("", "Nobody");
    rejected(
        &mut snap,
        &anonymous,
        propose_cmd("p", "x", json!(null), "chat"),
        "authenticated actor",
    );
    let system = Actor {
        id: "svc".to_string(),
        name: "svc".to_string(),
        kind: "system".to_string(),
    };
    rejected(
        &mut snap,
        &system,
        propose_cmd("p", "x", json!(null), "chat"),
        "unsupported actor kind",
    );
}

#[test]
fn revoked_members_receive_no_inbox_items() {
    let mut snap = snapshot();
    let id = propose(&mut snap, &bob(), "p-1", "chat");
    snap.members.retain(|member| member.id != "u-bob");
    let deliveries = ok(&mut snap, &alice(), resolve_cmd(&id, DECISION_ACCEPTED));
    assert!(deliveries.is_empty(), "{deliveries:?}");

    let assignment = assign(
        &mut snap,
        &alice(),
        "a-1",
        "u-carol",
        ASSIGNMENT_KIND_REVIEW,
    );
    snap.members.retain(|member| member.id != "u-alice");
    let accept = respond_cmd(&assignment, ASSIGNMENT_ACCEPTED, None);
    assert!(ok(&mut snap, &carol(), accept).is_empty());
}

#[test]
fn inbox_ids_are_deterministic_and_unique_per_recipient() {
    let base = snapshot();
    let cmd = propose_cmd("p-1", "Evaluate checkpoint 4", json!(["r-2"]), "chat");
    let mut one = base.clone();
    let mut two = base.clone();
    let first = apply_at(&mut one, &alice(), &cmd, NOW).unwrap();
    let second = apply_at(&mut two, &alice(), &cmd, NOW + 5_000).unwrap();
    let ids = |deliveries: &[Delivery]| {
        deliveries
            .iter()
            .map(|(_, item)| item.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&first),
        ids(&second),
        "redelivery of the same event upserts"
    );
    assert_eq!(one.decisions[0].id, two.decisions[0].id);
    let unique: std::collections::HashSet<_> = ids(&first).into_iter().collect();
    assert_eq!(unique.len(), first.len());

    let mut other_chat = base;
    other_chat.chat_id = "chat-2".to_string();
    let third = apply_at(&mut other_chat, &alice(), &cmd, NOW).unwrap();
    assert_ne!(ids(&first), ids(&third), "ids are scoped to the chat");
    assert_ne!(one.decisions[0].id, other_chat.decisions[0].id);
}

// ------------------------------------------------------------------ anchors

fn chart_anchor() -> Anchor {
    Anchor {
        kind: "chart_point".to_string(),
        resource: "artifact://loss.html".to_string(),
        revision: "rev-3".to_string(),
        selection: "series=eval;x=4".to_string(),
    }
}

/// `snapshot()` plus an artifact discussion `t-chart` on `m-1`.
fn snapshot_with_chart_thread() -> Snapshot {
    let mut snap = snapshot();
    let thread = Thread {
        id: "t-chart".to_string(),
        message_id: "m-1".to_string(),
        anchor: Some(chart_anchor()),
        replies: vec![reply("r-9", carol(), "Why does eval loss jump here?")],
        ..Default::default()
    };
    snap.threads.insert(0, thread);
    snap
}

#[test]
fn records_created_in_an_anchored_discussion_point_the_inbox_there() {
    let mut snap = snapshot_with_chart_thread();
    let mut cmd = question_cmd("q-1", POLICY_FIRST, json!(["u-bob"]));
    cmd["anchor"] = json!(chart_anchor());
    let deliveries = ok(&mut snap, &alice(), cmd);
    assert_eq!(deliveries[0].1.thread_id.as_deref(), Some("t-chart"));

    // Without an anchor the plain discussion of the message wins, even when
    // an artifact discussion of the same message is listed first.
    let review = assign_cmd("a-1", "u-bob", ASSIGNMENT_KIND_REVIEW);
    let plain = ok(&mut snap, &alice(), review);
    assert_eq!(plain[0].1.thread_id.as_deref(), Some("t-1"));

    let mut other = chart_anchor();
    other.revision = "rev-4".to_string();
    let mut stale = propose_cmd("p-1", "Pin rev-3", json!(["r-9"]), "thread");
    stale["anchor"] = json!(other);
    rejected(
        &mut snap,
        &alice(),
        stale,
        "no discussion with that `anchor`",
    );
    let mut malformed = propose_cmd("p-1", "Pin rev-3", json!(["r-9"]), "thread");
    malformed["anchor"] = json!("chart");
    rejected(&mut snap, &alice(), malformed, "`anchor` must be an object");
}

/// Bodies of the replies `author` has in `thread_id`, oldest first.
fn bodies<'a>(snap: &'a Snapshot, thread_id: &str, author: &Actor) -> Vec<&'a str> {
    snap.thread(thread_id)
        .expect("thread exists")
        .replies
        .iter()
        .filter(|reply| reply.author == *author)
        .map(|reply| reply.body.as_str())
        .collect()
}

#[test]
fn an_agent_answer_is_published_once_in_its_assignment_discussion() {
    let mut snap = snapshot();
    let id = assign(
        &mut snap,
        &alice(),
        "a-1",
        "agent-fern",
        ASSIGNMENT_KIND_REVIEW,
    );
    let impostor = Actor::user("agent-fern", "fern-27");
    let hijack = respond_cmd(&id, ASSIGNMENT_REPLIED, Some("hijack"));
    rejected(&mut snap, &impostor, hijack.clone(), "only fern-27");
    rejected(&mut snap, &bob(), hijack, "only fern-27");
    let blank = respond_cmd(&id, ASSIGNMENT_REPLIED, Some("  "));
    rejected(&mut snap, &fern(), blank, "needs a `body`");

    // Mail's default answer finishes a pending assignment with its text.
    let done = ok(
        &mut snap,
        &fern(),
        respond_cmd(&id, ASSIGNMENT_DONE, Some("LGTM, one nit")),
    );
    assert_eq!(snap.assignments[0].status, ASSIGNMENT_DONE);
    assert_eq!(snap.assignments[0].reply.as_deref(), Some("LGTM, one nit"));
    assert_eq!(recipients(&done), vec!["u-alice"]);
    assert_eq!(done[0].1.thread_id.as_deref(), Some("t-1"));
    let published = snap.threads[0].replies.last().unwrap();
    assert_eq!(published.author, fern());
    assert_eq!(published.body, "LGTM, one nit");
    assert_eq!((published.run_id.as_deref(), published.ask), (None, None));
    assert_eq!(bodies(&snap, "t-2", &fern()), Vec::<&str>::new());
    let terminal = respond_cmd(&id, ASSIGNMENT_DONE, Some("LGTM, one nit"));
    rejected(&mut snap, &fern(), terminal, "is done");

    // No body, no reply; the same answer again is the same reply; a new one is new.
    let request = assign(
        &mut snap,
        &alice(),
        "a-2",
        "agent-fern",
        ASSIGNMENT_KIND_REQUEST,
    );
    let count = snap.threads[0].replies.len();
    ok(
        &mut snap,
        &fern(),
        respond_cmd(&request, ASSIGNMENT_ACCEPTED, None),
    );
    assert_eq!(snap.threads[0].replies.len(), count);
    let answer = respond_cmd(&request, ASSIGNMENT_REPLIED, Some("Checkpoint 4"));
    let first = ok(&mut snap, &fern(), answer.clone());
    let again = ok(&mut snap, &fern(), answer);
    assert_eq!(first[0].1.id, again[0].1.id);
    assert_eq!(snap.threads[0].replies.len(), count + 1);
    let changed = respond_cmd(&request, ASSIGNMENT_REPLIED, Some("Checkpoint 5"));
    ok(&mut snap, &fern(), changed);
    let replies = &snap.threads[0].replies[count..];
    let answers: Vec<&str> = replies.iter().map(|reply| reply.body.as_str()).collect();
    assert_eq!(answers, ["Checkpoint 4", "Checkpoint 5"]);
    assert_ne!(replies[0].id, replies[1].id);
}

#[test]
fn an_agent_response_is_not_published_after_the_requester_loses_access() {
    let mut snap = snapshot();
    let id = assign(
        &mut snap,
        &alice(),
        "handoff",
        "agent-fern",
        ASSIGNMENT_KIND_HANDOFF,
    );
    snap.members.retain(|member| member.id != alice().id);
    rejected(
        &mut snap,
        &fern(),
        respond_cmd(&id, ASSIGNMENT_DONE, Some("Review complete")),
        "no longer has access",
    );
}

#[test]
fn only_agents_answering_by_mail_finish_pending_or_decline_accepted_work() {
    let mut snap = snapshot();
    let to_bob = assign(&mut snap, &alice(), "a-1", "u-bob", ASSIGNMENT_KIND_REVIEW);
    let finish = respond_cmd(&to_bob, ASSIGNMENT_DONE, Some("Done"));
    rejected(&mut snap, &bob(), finish, "cannot become done");
    ok(
        &mut snap,
        &bob(),
        respond_cmd(&to_bob, ASSIGNMENT_ACCEPTED, None),
    );
    let decline = respond_cmd(&to_bob, ASSIGNMENT_DECLINED, Some("No"));
    rejected(&mut snap, &bob(), decline, "cannot become declined");
    ok(
        &mut snap,
        &bob(),
        respond_cmd(&to_bob, ASSIGNMENT_REPLIED, Some("Halfway")),
    );
    assert_eq!(
        bodies(&snap, "t-1", &bob()),
        Vec::<&str>::new(),
        "a person's answer stays on the assignment"
    );

    let to_fern = assign(
        &mut snap,
        &alice(),
        "a-2",
        "agent-fern",
        ASSIGNMENT_KIND_REVIEW,
    );
    ok(
        &mut snap,
        &fern(),
        respond_cmd(&to_fern, ASSIGNMENT_ACCEPTED, Some("On it")),
    );
    let declined = ok(
        &mut snap,
        &fern(),
        respond_cmd(&to_fern, ASSIGNMENT_DECLINED, Some("Out of scope")),
    );
    assert_eq!(snap.assignments[1].status, ASSIGNMENT_DECLINED);
    assert!(
        declined[0].1.title.contains("fern-27 declined your review"),
        "{}",
        declined[0].1.title
    );
    assert_eq!(
        bodies(&snap, "t-1", &fern()),
        [
            "Checkpoint 4 is the latest restart",
            "On it",
            "Out of scope"
        ]
    );
}

#[test]
fn assignments_answer_in_the_exact_discussion_they_name_and_never_guess_one() {
    let mut snap = snapshot_with_chart_thread();
    let mut cmd = assign_cmd("a-1", "agent-fern", ASSIGNMENT_KIND_REVIEW);
    cmd["anchor"] = json!(chart_anchor());
    ok(&mut snap, &alice(), cmd.clone());
    assert_eq!(snap.assignments[0].anchor, Some(chart_anchor()));
    assert!(
        ok(&mut snap, &alice(), cmd).is_empty(),
        "a retry is a no-op"
    );
    let unanchored = assign_cmd("a-1", "agent-fern", ASSIGNMENT_KIND_REVIEW);
    rejected(&mut snap, &alice(), unanchored, "already used");
    let mut other = chart_anchor();
    other.selection = "series=train;x=4".to_string();
    let mut unknown = assign_cmd("a-2", "agent-fern", ASSIGNMENT_KIND_REVIEW);
    unknown["anchor"] = json!(other);
    rejected(
        &mut snap,
        &alice(),
        unknown,
        "no discussion with that `anchor`",
    );

    let id = snap.assignments[0].id.clone();
    let answer = respond_cmd(&id, ASSIGNMENT_REPLIED, Some("The jump is the restart"));
    let deliveries = ok(&mut snap, &fern(), answer);
    assert_eq!(deliveries[0].1.thread_id.as_deref(), Some("t-chart"));
    assert_eq!(
        bodies(&snap, "t-chart", &fern()),
        ["The jump is the restart"]
    );
    assert_eq!(
        bodies(&snap, "t-1", &fern()),
        ["Checkpoint 4 is the latest restart"]
    );

    // Without an anchor, and for assignments stored before anchors, the
    // plain discussion answers even though a typed one is listed first.
    let legacy: Assignment = serde_json::from_value(json!({
        "id": "asg_legacy",
        "message_id": "m-1",
        "body": "Review the restart",
        "author": alice(),
        "assignee": fern(),
        "kind": "review",
        "status": "pending",
        "created_at_ms": 1,
        "reply": null,
    }))
    .unwrap();
    assert_eq!(legacy.anchor, None);
    snap.assignments.push(legacy);
    let done = respond_cmd("asg_legacy", ASSIGNMENT_DONE, Some("Reviewed"));
    let deliveries = ok(&mut snap, &fern(), done);
    assert_eq!(deliveries[0].1.thread_id.as_deref(), Some("t-1"));
    assert_eq!(bodies(&snap, "t-1", &fern()).last(), Some(&"Reviewed"));
    assert_eq!(bodies(&snap, "t-chart", &fern()).len(), 1);

    // A message with only a typed discussion has no plain one to guess.
    snap.threads.retain(|thread| thread.id != "t-1");
    let to_bob = ok(
        &mut snap,
        &alice(),
        assign_cmd("a-3", "u-bob", ASSIGNMENT_KIND_REQUEST),
    );
    assert_eq!(to_bob[0].1.thread_id, None);
    let to_fern = assign(
        &mut snap,
        &alice(),
        "a-4",
        "agent-fern",
        ASSIGNMENT_KIND_REQUEST,
    );
    let lost = respond_cmd(&to_fern, ASSIGNMENT_REPLIED, Some("Where does this go?"));
    rejected(&mut snap, &fern(), lost, "discussion of request");
}

// ------------------------------------------------------------------ ballots

#[test]
fn team_ballot_arguments_are_validated() {
    let arguments = json!({
        "message_id": " m-1 ",
        "policy": "majority",
        "voters": ["u-bob", "u-carol"],
        "timeout_s": 30,
    });
    let expected = TeamBallot {
        message_id: Some("m-1".to_string()),
        policy: POLICY_MAJORITY.to_string(),
        voters: vec!["u-bob".to_string(), "u-carol".to_string()],
        timeout_s: 30,
    };
    assert_eq!(TeamBallot::parse(&arguments).unwrap(), expected);
    let defaults = TeamBallot::parse(&json!(r#"{"policy":"first"}"#)).unwrap();
    assert_eq!(defaults.message_id, None);
    assert!(defaults.voters.is_empty());
    assert_eq!(defaults.timeout_s, ballot::DEFAULT_TIMEOUT_S);
    assert!(!defaults.is_advisory());
    let advisory = TeamBallot::parse(&json!({"policy": "advisory"})).unwrap();
    assert!(advisory.is_advisory());
    assert_eq!(TeamBallot::fork_default().policy, POLICY_FIRST);
}

#[test]
fn malformed_team_ballot_arguments_are_rejected() {
    let error = |value: Value| TeamBallot::parse(&value).expect_err("must be rejected");
    assert!(error(json!({})).contains("`team.policy` is required"));
    assert!(error(json!({"policy": "plurality"})).contains("unknown `team.policy`"));
    assert!(error(json!({"policy": 1})).contains("must be a string"));
    let voters = json!({"policy": "first", "voters": "u-bob"});
    assert!(error(voters).contains("list of member"));
    let blank = json!({"policy": "first", "voters": [""]});
    assert!(error(blank).contains("member account ids"));
    let message = json!({"policy": "first", "message_id": 7});
    assert!(error(message).contains("must be a string"));
    let too_long = json!(ballot::MAX_TIMEOUT_S + 1);
    for timeout in [json!(0), too_long, json!("10"), json!(1.5)] {
        let message = error(json!({"policy": "first", "timeout_s": timeout}));
        assert!(message.contains("`team.timeout_s`"), "{message}");
    }
    assert!(error(json!(["first"])).contains("must be an object"));
    assert!(error(json!("not json")).contains("not valid JSON"));
}

#[test]
fn only_yes_no_and_single_select_questions_become_ballots() {
    let yes_no = ballot::ballot_options("yes_no", None).unwrap();
    assert_eq!(yes_no, vec!["yes", "no"]);
    let options = ["ckpt 3".to_string(), "ckpt 4".to_string()];
    let select = ballot::ballot_options("single_select", Some(&options)).unwrap();
    assert_eq!(select, options.to_vec());
    for kind in ["multi_select", "free_text"] {
        let message = ballot::ballot_options(kind, Some(&options)).unwrap_err();
        assert!(message.contains("yes_no or single_select"), "{message}");
    }
}

/// Posts a ballot as fern-27 the way `ask_questions` does and returns its id.
fn post_ballot(snap: &mut Snapshot, ballot: &TeamBallot, options: &[String]) -> String {
    let request_id = ballot::request_id("chat-1", "chat-1", "call-7");
    assert_eq!(request_id, ballot::request_id("chat-1", "chat-1", "call-7"));
    assert_ne!(request_id, ballot::request_id("chat-1", "run-1", "call-7"));
    let anchor = chart_anchor();
    let cmd = ballot::question_command(
        &request_id,
        "m-1",
        "Ship checkpoint 4?",
        options,
        ballot,
        Some(&anchor),
    );
    ok(snap, &fern(), cmd);
    let id = question_id("chat-1", &fern(), &request_id);
    assert_eq!(
        snap.questions.last().unwrap().id,
        id,
        "the caller can follow its ballot"
    );
    id
}

fn yes_no() -> Vec<String> {
    vec!["yes".to_string(), "no".to_string()]
}

#[test]
fn agent_ballot_round_trip_reports_the_decision_to_the_agent() {
    let mut snap = snapshot_with_chart_thread();
    let id = post_ballot(&mut snap, &TeamBallot::fork_default(), &yes_no());
    let posted = question(&snap, &id).clone();
    assert_eq!(posted.voters, vec!["u-alice", "u-bob", "u-carol"]);
    assert_eq!(posted.author, fern());
    assert!(!ballot::settled(&posted));
    rejected(
        &mut snap,
        &fern(),
        vote_cmd(&id, json!(0)),
        "not an eligible voter",
    );

    ok(&mut snap, &carol(), vote_cmd(&id, json!(1)));
    let decided = question(&snap, &id);
    assert!(ballot::settled(decided));
    let report = ballot::report(&snap, decided, "call-7", BallotWait::Settled, 12);
    assert_eq!(report["type"], ballot::TEAM_BALLOT_RESULT);
    assert_eq!(report["tool_call_id"], "call-7");
    assert_eq!(report["question_id"], json!(id));
    assert_eq!(report["outcome"], "decided");
    assert_eq!(report["status"], QUESTION_RESOLVED);
    assert_eq!(report["result"], json!({"index": 1, "option": "no"}));
    assert_eq!(
        report["tally"],
        json!([{"option": "yes", "votes": 0}, {"option": "no", "votes": 1}])
    );
    assert_eq!(
        report["ballots"][2],
        json!({"voter": "u-carol", "name": "Carol", "option": "no"})
    );
    assert_eq!(report["ballots"][0]["option"], Value::Null);
    assert_eq!(report["waited_s"], 12);
    let summary = report["summary"].as_str().unwrap();
    assert!(summary.contains("Decided \"no\""), "{summary}");
    assert!(report["note"]
        .as_str()
        .unwrap()
        .contains("never approves tools"));
    assert!(ballot::is_team_ballot_result(&report.to_string()));
}

#[test]
fn ballot_reports_ties_and_disagreement_without_a_decision() {
    let mut snap = snapshot_with_chart_thread();
    snap.members.push(dave());
    let majority = TeamBallot {
        policy: POLICY_MAJORITY.to_string(),
        ..TeamBallot::fork_default()
    };
    let id = post_ballot(&mut snap, &majority, &yes_no());
    for (voter, option) in [(alice(), 0), (bob(), 0), (carol(), 1), (dave(), 1)] {
        ok(&mut snap, &voter, vote_cmd(&id, json!(option)));
    }
    let tied = question(&snap, &id);
    assert!(ballot::settled(tied), "a tie ends the wait");
    let report = ballot::report(&snap, tied, "call-7", BallotWait::Settled, 3);
    assert_eq!(report["outcome"], "tie");
    assert_eq!(report["result"], Value::Null);
    let summary = report["summary"].as_str().unwrap();
    assert!(summary.contains("nothing was decided"), "{summary}");
    assert!(summary.contains("\"yes\" 2, \"no\" 2"), "{summary}");

    let mut snap = snapshot_with_chart_thread();
    let unanimous = TeamBallot {
        policy: POLICY_UNANIMOUS.to_string(),
        voters: vec!["u-bob".to_string(), "u-carol".to_string()],
        ..TeamBallot::fork_default()
    };
    let id = post_ballot(&mut snap, &unanimous, &yes_no());
    ok(&mut snap, &bob(), vote_cmd(&id, json!(0)));
    ok(&mut snap, &carol(), vote_cmd(&id, json!(1)));
    let split = question(&snap, &id);
    let report = ballot::report(&snap, split, "call-7", BallotWait::Settled, 3);
    assert_eq!(report["outcome"], "disagreement");
    assert_eq!(report["result"], Value::Null);
    assert!(report["summary"]
        .as_str()
        .unwrap()
        .contains("Nothing was decided"));
}

#[test]
fn advisory_and_timed_out_ballots_are_reported_as_open() {
    let mut snap = snapshot_with_chart_thread();
    let advisory = TeamBallot {
        policy: POLICY_ADVISORY.to_string(),
        ..TeamBallot::fork_default()
    };
    let id = post_ballot(&mut snap, &advisory, &yes_no());
    let open = question(&snap, &id);
    let report = ballot::report(&snap, open, "call-7", BallotWait::Posted, 0);
    assert_eq!(report["outcome"], "advisory_posted");
    assert_eq!(report["status"], QUESTION_OPEN);
    assert_eq!(report["result"], Value::Null);

    let mut snap = snapshot_with_chart_thread();
    let id = post_ballot(&mut snap, &TeamBallot::fork_default(), &yes_no());
    let waiting = question(&snap, &id);
    let report = ballot::report(&snap, waiting, "call-7", BallotWait::TimedOut, 600);
    assert_eq!(report["outcome"], "timed_out");
    let summary = report["summary"].as_str().unwrap();
    assert!(
        summary.contains("No outcome after 600s; 0 of 3"),
        "{summary}"
    );
    assert!(summary.contains("stays open"), "{summary}");
}

#[test]
fn only_ballot_reports_count_as_team_ballot_results() {
    assert!(!ballot::is_team_ballot_result(
        r#"{"type":"ask_questions","tool_call_id":"c"}"#
    ));
    assert!(!ballot::is_team_ballot_result("asked"));
    assert!(!ballot::is_team_ballot_result(r#"{"type":7}"#));
    assert!(ballot::is_team_ballot_result(r#"{"type":"team_ballot"}"#));
}
