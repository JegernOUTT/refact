//! Message-level delegation between people and agents: assignments, review
//! and handoff requests, requests, challenges and blockers.
//!
//! Handshake: `pending -> accepted | declined | replied`,
//! `accepted -> done | replied`, `replied -> done | replied`; `done` and
//! `declined` are terminal. An agent, answering through mail, may also move
//! `pending -> done` and `accepted -> declined`. Only the assignee responds
//! and `replied` carries a body. Assigning never transfers the parent's goal,
//! approvals or cancellation authority; an agent assignee is reached by the
//! store through `directory::dispatch_assignment` after the record is
//! persisted.
//!
//! An assignment belongs to one discussion of its message: the typed one its
//! `anchor` names, else the plain one, never another typed discussion. An
//! agent assignee's response with a body is also its reply in that
//! discussion; the reply id derives from the response, so a repeated
//! response is published once.

use serde_json::Value;

use super::super::types::{Assignment, Reply, Snapshot};
use super::{
    body_field, display_name, id_field, main_message_id, optional_body_field, required_str,
    snippet, Ctx, Delivery, Outbox, ASSIGNMENT_ACCEPTED, ASSIGNMENT_DECLINED, ASSIGNMENT_DONE,
    ASSIGNMENT_KINDS, ASSIGNMENT_KIND_BLOCKER, ASSIGNMENT_KIND_CHALLENGE, ASSIGNMENT_KIND_HANDOFF,
    ASSIGNMENT_KIND_REQUEST, ASSIGNMENT_KIND_REVIEW, ASSIGNMENT_PENDING, ASSIGNMENT_REPLIED,
    INBOX_ASSIGNMENT_RESPONSE,
};

/// Whether the assignee may move an assignment from `from` to `to`.
pub fn assignment_transition_allowed(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        (ASSIGNMENT_PENDING, ASSIGNMENT_ACCEPTED)
            | (ASSIGNMENT_PENDING, ASSIGNMENT_DECLINED)
            | (ASSIGNMENT_PENDING, ASSIGNMENT_REPLIED)
            | (ASSIGNMENT_ACCEPTED, ASSIGNMENT_DONE)
            | (ASSIGNMENT_ACCEPTED, ASSIGNMENT_REPLIED)
            | (ASSIGNMENT_REPLIED, ASSIGNMENT_DONE)
            | (ASSIGNMENT_REPLIED, ASSIGNMENT_REPLIED)
    )
}

pub(super) fn assign(
    snapshot: &mut Snapshot,
    ctx: &Ctx,
    cmd: &Value,
) -> Result<Vec<Delivery>, String> {
    let id = super::record_id("asg", snapshot, ctx, cmd)?;
    let message_id = main_message_id(snapshot, cmd)?;
    let anchor = super::anchor_field(cmd)?;
    let thread_id = super::exact_thread(snapshot, &message_id, anchor.as_ref())?;
    let body = body_field(cmd)?;
    let kind = required_str(cmd, "kind")?;
    if !ASSIGNMENT_KINDS.contains(&kind) {
        return Err(format!(
            "unknown assignment kind `{kind}`; expected one of {}",
            ASSIGNMENT_KINDS.join(", ")
        ));
    }
    let assignee_id = id_field(cmd, "assignee_id")?;
    if assignee_id == ctx.actor.id {
        return Err("you cannot assign work to yourself".to_string());
    }
    let assignee = snapshot.actor(assignee_id).ok_or_else(|| {
        format!("unknown assignee {assignee_id}: not a member of this chat or a project agent")
    })?;

    if let Some(existing) = snapshot
        .assignments
        .iter()
        .find(|assignment| assignment.id == id)
    {
        let same = existing.message_id == message_id
            && existing.anchor == anchor
            && existing.body == body
            && existing.kind == kind
            && existing.assignee.id == assignee.id;
        return if same {
            Ok(Vec::new())
        } else {
            Err("`request_id` was already used for a different assignment".to_string())
        };
    }

    let assignment = Assignment {
        id,
        message_id,
        anchor,
        body,
        author: ctx.actor.clone(),
        assignee,
        kind: kind.to_string(),
        status: ASSIGNMENT_PENDING.to_string(),
        created_at_ms: ctx.now_ms,
        reply: None,
    };

    let mut outbox = Outbox::new(snapshot, ctx).in_thread(thread_id);
    outbox.notify(
        &assignment.assignee.id,
        &assignment.kind,
        &assignment.id,
        ASSIGNMENT_PENDING,
        &assignment.message_id,
        assignment_title(ctx, &assignment),
    );
    let deliveries = outbox.finish();
    snapshot.assignments.push(assignment);
    Ok(deliveries)
}

pub(super) fn respond(
    snapshot: &mut Snapshot,
    ctx: &Ctx,
    cmd: &Value,
) -> Result<Vec<Delivery>, String> {
    let assignment_id = id_field(cmd, "assignment_id")?;
    let status = required_str(cmd, "status")?;
    if ![
        ASSIGNMENT_ACCEPTED,
        ASSIGNMENT_DECLINED,
        ASSIGNMENT_DONE,
        ASSIGNMENT_REPLIED,
    ]
    .contains(&status)
    {
        return Err(format!(
            "unknown response `{status}`; expected accepted, declined, done or replied"
        ));
    }
    let body = optional_body_field(cmd)?;
    if status == ASSIGNMENT_REPLIED && body.is_none() {
        return Err("a reply needs a `body`".to_string());
    }
    let index = snapshot
        .assignments
        .iter()
        .position(|assignment| assignment.id == assignment_id)
        .ok_or_else(|| format!("unknown assignment {assignment_id}"))?;
    let assignment = &snapshot.assignments[index];
    if assignment.assignee.id != ctx.actor.id || assignment.assignee.kind != ctx.actor.kind {
        return Err(format!(
            "only {} can respond to this {}",
            display_name(&assignment.assignee),
            assignment.kind
        ));
    }
    // An agent answers through mail, which may also finish a pending
    // assignment or decline an accepted one (`mail::answer_allowed`).
    let by_mail = assignment.assignee.is_agent()
        && matches!(
            (assignment.status.as_str(), status),
            (ASSIGNMENT_PENDING, ASSIGNMENT_DONE) | (ASSIGNMENT_ACCEPTED, ASSIGNMENT_DECLINED)
        );
    if !by_mail && !assignment_transition_allowed(&assignment.status, status) {
        return Err(format!(
            "{} {assignment_id} is {}; it cannot become {status}",
            assignment.kind, assignment.status
        ));
    }

    let at = super::thread_at(snapshot, &assignment.message_id, assignment.anchor.as_ref());
    let answer = match (&body, assignment.assignee.is_agent()) {
        (Some(body), true) => {
            if assignment.author.is_user()
                && !super::is_user_member(snapshot, &assignment.author.id)
            {
                return Err("the person who assigned this work no longer has access".into());
            }
            let at = at.ok_or_else(|| {
                format!(
                    "the discussion of {} {assignment_id} is missing",
                    assignment.kind
                )
            })?;
            let reply = agent_reply(snapshot, ctx, assignment, status, body);
            let fresh = snapshot.threads[at]
                .replies
                .iter()
                .all(|existing| existing.id != reply.id);
            fresh.then_some((at, reply))
        }
        _ => None,
    };
    let thread_id = at.map(|at| snapshot.threads[at].id.clone());

    let detail = body.as_deref().unwrap_or(&assignment.body);
    let title = format!(
        "{} {} your {}: {}",
        display_name(ctx.actor),
        response_verb(status),
        assignment.kind,
        snippet(detail)
    );
    let event = format!(
        "{status}:{}",
        super::digest(&[body.as_deref().unwrap_or_default()])
    );
    let mut outbox = Outbox::new(snapshot, ctx).in_thread(thread_id);
    outbox.notify(
        &assignment.author.id,
        INBOX_ASSIGNMENT_RESPONSE,
        &assignment.id,
        &event,
        &assignment.message_id,
        title,
    );
    let deliveries = outbox.finish();

    let assignment = &mut snapshot.assignments[index];
    assignment.status = status.to_string();
    if let Some(body) = body {
        assignment.reply = Some(body);
    }
    if let Some((at, reply)) = answer {
        snapshot.threads[at].replies.push(reply);
    }
    Ok(deliveries)
}

/// An agent assignee's response as its reply in the assignment's discussion.
fn agent_reply(
    snapshot: &Snapshot,
    ctx: &Ctx,
    assignment: &Assignment,
    status: &str,
    body: &str,
) -> Reply {
    let id = super::digest(&[
        "assignment_response",
        &snapshot.chat_id,
        &assignment.id,
        status,
        body,
    ]);
    Reply {
        id: format!("rep_{id}"),
        author: ctx.actor.clone(),
        body: body.to_string(),
        created_at_ms: ctx.now_ms,
        ..Default::default()
    }
}

fn response_verb(status: &str) -> &'static str {
    match status {
        ASSIGNMENT_ACCEPTED => "accepted",
        ASSIGNMENT_DECLINED => "declined",
        ASSIGNMENT_DONE => "completed",
        _ => "replied to",
    }
}

fn assignment_title(ctx: &Ctx, assignment: &Assignment) -> String {
    let who = display_name(ctx.actor);
    let what = snippet(&assignment.body);
    match assignment.kind.as_str() {
        ASSIGNMENT_KIND_REVIEW => format!("{who} requested your review: {what}"),
        ASSIGNMENT_KIND_HANDOFF => format!("{who} handed off to you: {what}"),
        ASSIGNMENT_KIND_REQUEST => format!("{who} sent you a request: {what}"),
        ASSIGNMENT_KIND_CHALLENGE => format!("{who} challenged you: {what}"),
        ASSIGNMENT_KIND_BLOCKER => format!("Blocker from {who}: {what}"),
        _ => format!("{who} assigned you: {what}"),
    }
}
