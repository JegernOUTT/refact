//! Collaborative questions with a voter set frozen at creation.
//!
//! - `first`: the first eligible vote decides.
//! - `assigned`: exactly one assigned voter decides.
//! - `majority`: an option with more than half of the frozen voters wins;
//!   with every vote in and no majority the question is a `tie` (leading
//!   options tied) or a `disagreement`.
//! - `unanimous`: every voter must pick the same option; differing votes are a
//!   `disagreement`.
//! - `advisory`: votes are recorded, nothing is decided; `closed` once every
//!   voter answered.
//!
//! Votes may change until the question is `resolved` or `closed`. A vote is an
//! opinion, never an authorization: nothing here touches runs or approvals.

use serde_json::Value;

use super::super::types::{Question, Snapshot};
use super::{
    body_field, display_name, id_field, main_message_id, required_str, snippet, string_list, Ctx,
    Delivery, Outbox, INBOX_QUESTION, INBOX_QUESTION_RESOLVED, MAX_OPTIONS, MAX_OPTION_CHARS,
    MAX_VOTERS, MIN_OPTIONS, POLICIES, POLICY_ADVISORY, POLICY_ASSIGNED, POLICY_FIRST,
    POLICY_MAJORITY, POLICY_UNANIMOUS, QUESTION_CLOSED, QUESTION_DISAGREEMENT, QUESTION_OPEN,
    QUESTION_RESOLVED, QUESTION_TIE,
};

/// Status and binding result of a question from its frozen voters and their
/// current votes. Votes of non-voters and out-of-range options are ignored.
pub fn question_outcome(question: &Question) -> (&'static str, Option<u32>) {
    let mut tally = vec![0usize; question.options.len()];
    for (voter, option) in &question.votes {
        let option = *option as usize;
        if question.voters.contains(voter) && option < tally.len() {
            tally[option] += 1;
        }
    }
    let voters = question.voters.len();
    let cast: usize = tally.iter().sum();
    let leader = tally
        .iter()
        .enumerate()
        .max_by_key(|(index, count)| (**count, std::cmp::Reverse(*index)))
        .map(|(index, count)| (index as u32, *count));
    let distinct = tally.iter().filter(|count| **count > 0).count();
    match question.policy.as_str() {
        POLICY_FIRST | POLICY_ASSIGNED => match leader {
            Some((option, count)) if count > 0 => (QUESTION_RESOLVED, Some(option)),
            _ => (QUESTION_OPEN, None),
        },
        POLICY_MAJORITY => match leader {
            Some((option, count)) if count * 2 > voters => (QUESTION_RESOLVED, Some(option)),
            Some((_, count)) if voters > 0 && cast >= voters => {
                let tied = tally.iter().filter(|other| **other == count).count() > 1;
                (
                    if tied {
                        QUESTION_TIE
                    } else {
                        QUESTION_DISAGREEMENT
                    },
                    None,
                )
            }
            _ => (QUESTION_OPEN, None),
        },
        POLICY_UNANIMOUS => match leader {
            _ if distinct > 1 => (QUESTION_DISAGREEMENT, None),
            Some((option, count)) if voters > 0 && count >= voters => {
                (QUESTION_RESOLVED, Some(option))
            }
            _ => (QUESTION_OPEN, None),
        },
        POLICY_ADVISORY if voters > 0 && cast >= voters => (QUESTION_CLOSED, None),
        _ => (QUESTION_OPEN, None),
    }
}

fn is_final(status: &str) -> bool {
    status == QUESTION_RESOLVED || status == QUESTION_CLOSED
}

pub(super) fn create(
    snapshot: &mut Snapshot,
    ctx: &Ctx,
    cmd: &Value,
) -> Result<Vec<Delivery>, String> {
    let id = super::record_id("q", snapshot, ctx, cmd)?;
    let message_id = main_message_id(snapshot, cmd)?;
    let thread_id = super::anchored_thread(snapshot, cmd, &message_id)?;
    let body = body_field(cmd)?;
    let policy = required_str(cmd, "policy")?;
    if !POLICIES.contains(&policy) {
        return Err(format!(
            "unknown voting policy `{policy}`; expected one of {}",
            POLICIES.join(", ")
        ));
    }
    let options = validate_options(cmd)?;
    let requested_voters = string_list(cmd, "voters")?;
    let voters = freeze_voters(snapshot, policy, &requested_voters)?;

    if let Some(existing) = snapshot.questions.iter().find(|question| question.id == id) {
        let same = existing.message_id == message_id
            && existing.body == body
            && existing.policy == policy
            && existing.options == options
            && (requested_voters.is_empty() || existing.voters == voters);
        return if same {
            Ok(Vec::new())
        } else {
            Err("`request_id` was already used for a different question".to_string())
        };
    }

    let question = Question {
        id,
        message_id,
        body,
        author: ctx.actor.clone(),
        options,
        policy: policy.to_string(),
        voters,
        votes: Default::default(),
        result: None,
        created_at_ms: ctx.now_ms,
        status: QUESTION_OPEN.to_string(),
    };

    let mut outbox = Outbox::new(snapshot, ctx).in_thread(thread_id);
    let title = format!(
        "{} asks you to vote ({}): {}",
        display_name(ctx.actor),
        question.policy,
        snippet(&question.body)
    );
    for voter in &question.voters {
        outbox.notify(
            voter,
            INBOX_QUESTION,
            &question.id,
            QUESTION_OPEN,
            &question.message_id,
            title.clone(),
        );
    }
    let deliveries = outbox.finish();
    snapshot.questions.push(question);
    Ok(deliveries)
}

pub(super) fn vote(
    snapshot: &mut Snapshot,
    ctx: &Ctx,
    cmd: &Value,
) -> Result<Vec<Delivery>, String> {
    let question_id = id_field(cmd, "question_id")?;
    let option = match cmd.get("option") {
        Some(value) => value
            .as_u64()
            .ok_or_else(|| "`option` must be a non-negative integer index".to_string())?,
        None => return Err("`option` is required".to_string()),
    };
    let index = snapshot
        .questions
        .iter()
        .position(|question| question.id == question_id)
        .ok_or_else(|| format!("unknown question {question_id}"))?;
    let question = &snapshot.questions[index];
    let current = current_status(question);
    if is_final(current) {
        return Err(format!("question {question_id} is already {current}"));
    }
    if !ctx.actor.is_user() || !question.voters.contains(&ctx.actor.id) {
        return Err(format!(
            "you are not an eligible voter on question {question_id}"
        ));
    }
    if option >= question.options.len() as u64 {
        return Err(format!(
            "option {option} is out of range; question {question_id} has {} options",
            question.options.len()
        ));
    }
    let option = option as u32;
    if question.votes.get(&ctx.actor.id) == Some(&option) {
        return Ok(Vec::new());
    }

    let mut next = question.clone();
    next.votes.insert(ctx.actor.id.clone(), option);
    let (status, result) = question_outcome(&next);
    next.status = status.to_string();
    next.result = result;

    let mut outbox = Outbox::new(snapshot, ctx);
    if status != current && status != QUESTION_OPEN {
        let title = match (status, result) {
            (QUESTION_RESOLVED, Some(option)) => format!(
                "Decided \"{}\": {}",
                snippet(&next.options[option as usize]),
                snippet(&next.body)
            ),
            (QUESTION_TIE, _) => format!("Vote tied: {}", snippet(&next.body)),
            (QUESTION_DISAGREEMENT, _) => format!("No agreement yet: {}", snippet(&next.body)),
            _ => format!("All votes in: {}", snippet(&next.body)),
        };
        let event = format!(
            "{status}:{}",
            result.map(|r| r.to_string()).unwrap_or_default()
        );
        let mut recipients = vec![next.author.id.clone()];
        recipients.extend(next.voters.iter().cloned());
        for recipient in &recipients {
            outbox.notify(
                recipient,
                INBOX_QUESTION_RESOLVED,
                &next.id,
                &event,
                &next.message_id,
                title.clone(),
            );
        }
    }
    let deliveries = outbox.finish();
    snapshot.questions[index] = next;
    Ok(deliveries)
}

/// The stored status, recomputed for records written before `status` existed.
fn current_status(question: &Question) -> &'static str {
    match question.status.as_str() {
        QUESTION_OPEN => QUESTION_OPEN,
        QUESTION_RESOLVED => QUESTION_RESOLVED,
        QUESTION_TIE => QUESTION_TIE,
        QUESTION_DISAGREEMENT => QUESTION_DISAGREEMENT,
        QUESTION_CLOSED => QUESTION_CLOSED,
        _ => question_outcome(question).0,
    }
}

fn validate_options(cmd: &Value) -> Result<Vec<String>, String> {
    let options = string_list(cmd, "options")?;
    if options.len() < MIN_OPTIONS || options.len() > MAX_OPTIONS {
        return Err(format!(
            "a question needs {MIN_OPTIONS} to {MAX_OPTIONS} options, got {}",
            options.len()
        ));
    }
    for (index, option) in options.iter().enumerate() {
        if option.chars().count() > MAX_OPTION_CHARS {
            return Err(format!(
                "option {index} exceeds {MAX_OPTION_CHARS} characters"
            ));
        }
        if options[..index]
            .iter()
            .any(|earlier| earlier.eq_ignore_ascii_case(option))
        {
            return Err(format!("option \"{option}\" is listed twice"));
        }
    }
    Ok(options)
}

/// Freeze the voter set: the requested people, or every current user member
/// when none were named. Voters are user members only; `assigned` needs
/// exactly one.
fn freeze_voters(
    snapshot: &Snapshot,
    policy: &str,
    requested: &[String],
) -> Result<Vec<String>, String> {
    let voters: Vec<String> = if requested.is_empty() {
        if policy == POLICY_ASSIGNED {
            return Err("the assigned policy needs exactly one voter".to_string());
        }
        let mut all: Vec<String> = Vec::new();
        for member in snapshot.members.iter().filter(|member| member.is_user()) {
            if !all.contains(&member.id) {
                all.push(member.id.clone());
            }
        }
        all
    } else {
        let mut chosen: Vec<String> = Vec::with_capacity(requested.len());
        for voter in requested {
            if chosen.contains(voter) {
                return Err(format!("voter {voter} is listed twice"));
            }
            if !super::is_user_member(snapshot, voter) {
                return Err(if snapshot.agents.iter().any(|agent| &agent.id == voter) {
                    format!("agent {voter} cannot vote; voters are chat members")
                } else {
                    format!("voter {voter} is not a member of this chat")
                });
            }
            chosen.push(voter.clone());
        }
        chosen
    };
    if voters.is_empty() {
        return Err("the question has no eligible voters".to_string());
    }
    if voters.len() > MAX_VOTERS {
        return Err(format!("a question can have at most {MAX_VOTERS} voters"));
    }
    if policy == POLICY_ASSIGNED && voters.len() != 1 {
        return Err("the assigned policy needs exactly one voter".to_string());
    }
    Ok(voters)
}
