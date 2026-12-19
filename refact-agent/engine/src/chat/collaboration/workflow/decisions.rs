//! Decisions: any participant proposes from cited messages, only people
//! ratify. `proposed -> accepted | rejected`, `accepted -> superseded`;
//! `rejected` and `superseded` are terminal. Accepting a proposal that
//! `supersedes` an accepted decision supersedes it in the same command.

use serde_json::Value;

use super::super::types::{
    Decision, Snapshot, DECISION_ACCEPTED, DECISION_PROPOSED, DECISION_REJECTED,
    DECISION_SUPERSEDED,
};
use super::{
    body_field, display_name, id_field, main_message_id, optional_str, record_id, required_str,
    snippet, string_list, Ctx, Delivery, Outbox, INBOX_DECISION_PROPOSED, INBOX_DECISION_RESOLVED,
    MAX_SOURCES, SCOPES,
};

/// Rank of a decision scope, narrowest first; `None` for an unknown scope.
pub fn scope_rank(scope: &str) -> Option<usize> {
    SCOPES.iter().position(|known| *known == scope)
}

/// Whether a person may move a decision from `from` to `to`.
pub fn decision_transition_allowed(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        (DECISION_PROPOSED, DECISION_ACCEPTED)
            | (DECISION_PROPOSED, DECISION_REJECTED)
            | (DECISION_ACCEPTED, DECISION_SUPERSEDED)
    )
}

pub(super) fn propose(
    snapshot: &mut Snapshot,
    ctx: &Ctx,
    cmd: &Value,
) -> Result<Vec<Delivery>, String> {
    let id = record_id("dec", snapshot, ctx, cmd)?;
    let message_id = main_message_id(snapshot, cmd)?;
    let thread_id = super::anchored_thread(snapshot, cmd, &message_id)?;
    let body = body_field(cmd)?;
    let scope = required_str(cmd, "scope")?;
    let scope_level = scope_rank(scope).ok_or_else(|| {
        format!(
            "unknown decision scope `{scope}`; expected one of {}",
            SCOPES.join(", ")
        )
    })?;
    let sources = validate_sources(snapshot, cmd, &message_id)?;
    let supersedes = optional_str(cmd, "supersedes")?.map(str::to_string);

    if let Some(existing) = snapshot.decisions.iter().find(|decision| decision.id == id) {
        let same = existing.message_id == message_id
            && existing.body == body
            && existing.sources == sources
            && existing.scope == scope
            && existing.supersedes == supersedes;
        return if same {
            Ok(Vec::new())
        } else {
            Err("`request_id` was already used for a different proposal".to_string())
        };
    }

    if let Some(target_id) = &supersedes {
        let target = snapshot
            .decisions
            .iter()
            .find(|decision| &decision.id == target_id)
            .ok_or_else(|| format!("cannot supersede unknown decision {target_id}"))?;
        if target.status != DECISION_ACCEPTED {
            return Err(format!(
                "only an accepted decision can be superseded; {target_id} is {}",
                target.status
            ));
        }
        let target_level = scope_rank(&target.scope).unwrap_or(0);
        if ctx.actor.is_agent() && scope_level > target_level {
            return Err(format!(
                "an agent cannot widen a ratified decision from `{}` to `{scope}`; ask a person to propose it",
                target.scope
            ));
        }
    }

    let decision = Decision {
        id,
        message_id,
        body,
        author: ctx.actor.clone(),
        sources,
        scope: scope.to_string(),
        status: DECISION_PROPOSED.to_string(),
        created_at_ms: ctx.now_ms,
        supersedes,
    };

    let mut outbox = Outbox::new(snapshot, ctx).in_thread(thread_id);
    let title = format!(
        "{} proposed a {} decision: {}",
        display_name(ctx.actor),
        decision.scope,
        snippet(&decision.body)
    );
    for member in &snapshot.members {
        outbox.notify(
            &member.id,
            INBOX_DECISION_PROPOSED,
            &decision.id,
            DECISION_PROPOSED,
            &decision.message_id,
            title.clone(),
        );
    }
    let deliveries = outbox.finish();
    snapshot.decisions.push(decision);
    Ok(deliveries)
}

pub(super) fn resolve(
    snapshot: &mut Snapshot,
    ctx: &Ctx,
    cmd: &Value,
) -> Result<Vec<Delivery>, String> {
    if !ctx.actor.is_user() {
        return Err("only people can ratify decisions; agents may propose them".to_string());
    }
    let decision_id = id_field(cmd, "decision_id")?;
    let status = required_str(cmd, "status")?;
    if ![DECISION_ACCEPTED, DECISION_REJECTED, DECISION_SUPERSEDED].contains(&status) {
        return Err(format!(
            "unknown decision status `{status}`; expected accepted, rejected or superseded"
        ));
    }
    let index = snapshot
        .decisions
        .iter()
        .position(|decision| decision.id == decision_id)
        .ok_or_else(|| format!("unknown decision {decision_id}"))?;
    let decision = &snapshot.decisions[index];
    if !decision_transition_allowed(&decision.status, status) {
        return Err(format!(
            "decision {decision_id} is {}; it cannot become {status}",
            decision.status
        ));
    }

    let mut replaced = None;
    if status == DECISION_ACCEPTED {
        if let Some(target_id) = &decision.supersedes {
            let target = snapshot
                .decisions
                .iter()
                .position(|candidate| &candidate.id == target_id)
                .ok_or_else(|| format!("superseded decision {target_id} no longer exists"))?;
            if snapshot.decisions[target].status != DECISION_ACCEPTED {
                return Err(format!(
                    "decision {target_id} is already {}; this proposal is stale",
                    snapshot.decisions[target].status
                ));
            }
            replaced = Some(target);
        }
    }

    let resolver = display_name(ctx.actor);
    let mut outbox = Outbox::new(snapshot, ctx);
    outbox.notify(
        &decision.author.id,
        INBOX_DECISION_RESOLVED,
        &decision.id,
        status,
        &decision.message_id,
        format!(
            "{resolver} {status} your decision: {}",
            snippet(&decision.body)
        ),
    );
    if let Some(target) = replaced {
        let old = &snapshot.decisions[target];
        outbox.notify(
            &old.author.id,
            INBOX_DECISION_RESOLVED,
            &old.id,
            DECISION_SUPERSEDED,
            &old.message_id,
            format!(
                "{resolver} superseded your decision: {}",
                snippet(&old.body)
            ),
        );
    }
    let deliveries = outbox.finish();

    snapshot.decisions[index].status = status.to_string();
    if let Some(target) = replaced {
        snapshot.decisions[target].status = DECISION_SUPERSEDED.to_string();
    }
    Ok(deliveries)
}

/// Sources default to the anchoring message. Every source must name the
/// anchoring message, a main message with a thread, a reply or an existing
/// decision of this chat.
fn validate_sources(
    snapshot: &Snapshot,
    cmd: &Value,
    message_id: &str,
) -> Result<Vec<String>, String> {
    let mut requested = string_list(cmd, "sources")?;
    if requested.is_empty() {
        requested.push(message_id.to_string());
    }
    if requested.len() > MAX_SOURCES {
        return Err(format!("a decision can cite at most {MAX_SOURCES} sources"));
    }
    let mut sources: Vec<String> = Vec::with_capacity(requested.len());
    for source in requested {
        if sources.contains(&source) {
            return Err(format!("source {source} is cited twice"));
        }
        let known = source == message_id
            || snapshot.knows_target(&source)
            || snapshot
                .decisions
                .iter()
                .any(|decision| decision.id == source);
        if !known {
            return Err(format!(
                "unknown source {source}: not a message, reply or decision of this chat"
            ));
        }
        sources.push(source);
    }
    Ok(sources)
}
