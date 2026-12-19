//! Provider-facing protocol of thread runs (pinned for E2E tests).
//!
//! Everything a fork model is told about its role, and the only syntax the
//! engine parses from its answers, lives here:
//!
//! * The question is presented in one `user` message appended after the frozen
//!   main history: a `# Thread question` brief with the anchor reference, the
//!   thread transcript through the question (`## Thread so far`, `## Question`)
//!   and `## How to answer`.
//! * The final assistant message without tool calls is published verbatim as
//!   the participant's reply. Nothing else (reasoning, tool output, drafts) is.
//! * Discussion and consensus runs use one stance line at the very end of a
//!   contribution: `STANCE: PROPOSE`, `STANCE: AGREE C<n>`,
//!   `STANCE: OBJECT C<n>: <reason>`, `STANCE: CONTINUE` or (discussion only)
//!   `STANCE: DONE`. Contributions are labelled `C1, C2, …` in run order.
//!   A missing or malformed stance is `CONTINUE`: silence is never assent.
//! * The engine is the moderator. Agreement is computed deterministically: a
//!   proposal `Cp` (a contribution whose stance was `PROPOSE`) is agreed when
//!   its author's latest contribution is `Cp` itself (or `AGREE Cp`) and every
//!   other participant's latest stance is `AGREE Cp`. Contradictory agreements
//!   (to different proposals) are not agreement. At the turn cap the run stops
//!   as `limited` with every participant's position; it is never reported as
//!   consensus.

use crate::chat::collaboration::types::{MODE_CONSENSUS, MODE_DISCUSSION, MODE_INDEPENDENT};

/// `SubchatConfig::tool_name` of fork turns (attribution and internal trace link type).
pub const FORK_TOOL_NAME: &str = "collaboration_thread";
/// Reserved prefix of every synthetic fork chat id: `collab-<run>-p<i>-t<turn>`.
pub const FORK_CHAT_PREFIX: &str = "collab-";
/// Prefix of participant actor ids: `collab:<run>:p<i>`.
pub const PARTICIPANT_PREFIX: &str = "collab:";
/// Prefix of the model entry that marks a run delegated to an existing agent.
pub const NAMED_MODEL_PREFIX: &str = "agent:";
/// Most participants one Ask may start.
pub const MAX_PARTICIPANTS: usize = 8;
/// Tool/model steps one contribution may take before it is forced to answer.
pub const FORK_MAX_STEPS: usize = 100;
/// Output budget when neither the main chat nor the model record sets one.
pub const DEFAULT_MAX_NEW_TOKENS: usize = 16_384;
/// Character budget of the thread transcript inside the brief.
pub const THREAD_TRANSCRIPT_CHARS: usize = 60_000;
/// Character budget of the anchor excerpt.
pub const ANCHOR_EXCERPT_CHARS: usize = 300;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stance {
    Propose,
    Agree(usize),
    Object(Option<usize>, String),
    Continue,
    Done,
}

impl Stance {
    pub fn describe(&self, own: usize) -> String {
        match self {
            Stance::Propose => format!("proposes C{own}"),
            Stance::Agree(target) => format!("agrees with C{target}"),
            Stance::Object(Some(target), reason) if reason.is_empty() => {
                format!("objects to C{target}")
            }
            Stance::Object(Some(target), reason) => format!("objects to C{target}: {reason}"),
            Stance::Object(None, reason) if reason.is_empty() => "objects".to_string(),
            Stance::Object(None, reason) => format!("objects: {reason}"),
            Stance::Continue => "continues without a position".to_string(),
            Stance::Done => "has nothing further to add".to_string(),
        }
    }
}

fn parse_label(token: &str) -> Option<usize> {
    let token = token
        .trim()
        .trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '`' | '*' | '.' | ',' | ':'));
    let digits = token
        .strip_prefix('C')
        .or_else(|| token.strip_prefix('c'))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n > 0)
}

/// The stance of a contribution: its last non-empty line, decorations stripped.
pub fn parse_stance(text: &str) -> Stance {
    let Some(line) = text
        .lines()
        .map(str::trim)
        .rev()
        .find(|line| !line.is_empty())
    else {
        return Stance::Continue;
    };
    let line = line
        .trim_matches(|c: char| matches!(c, '*' | '_' | '`' | '>' | ' '))
        .trim();
    let Some(prefix) = line.get(..7) else {
        return Stance::Continue;
    };
    if !prefix.eq_ignore_ascii_case("STANCE:") {
        return Stance::Continue;
    }
    let rest = line[7..].trim();
    let (word, tail) = match rest.find(char::is_whitespace) {
        Some(at) => (&rest[..at], rest[at..].trim()),
        None => (rest, ""),
    };
    match word.trim_end_matches(':').to_ascii_uppercase().as_str() {
        "PROPOSE" => Stance::Propose,
        "AGREE" => tail
            .split_whitespace()
            .next()
            .and_then(parse_label)
            .map_or(Stance::Continue, Stance::Agree),
        "OBJECT" => {
            let (label, reason) = match tail.split_once(':') {
                Some((label, reason)) => (parse_label(label), reason.trim()),
                None => match tail.split_whitespace().next().and_then(parse_label) {
                    Some(label) => (
                        Some(label),
                        tail[tail.find(char::is_whitespace).unwrap_or(tail.len())..].trim(),
                    ),
                    None => (None, tail),
                },
            };
            Stance::Object(label, reason.chars().take(300).collect())
        }
        "DONE" => Stance::Done,
        _ => Stance::Continue,
    }
}

/// One published contribution of a run, numbered from 1 in publication order.
#[derive(Clone, Debug)]
pub struct Contribution {
    pub label: usize,
    pub participant: usize,
    pub stance: Stance,
}

/// The stance a contribution may hold given what its author had seen: the
/// labels of earlier contributions in its input (`seen`, highest label shown)
/// and which of them were proposals. Agreeing with a proposal the author could
/// not have read (a blind first answer saying `AGREE C2`, or a later label)
/// is not an agreement; it counts as `CONTINUE`.
pub fn admit(stance: Stance, seen: usize, earlier: &[Contribution]) -> Stance {
    let proposal = |label: usize| {
        label <= seen
            && earlier
                .iter()
                .any(|c| c.label == label && c.stance == Stance::Propose)
    };
    match stance {
        Stance::Agree(target) if proposal(target) => Stance::Agree(target),
        Stance::Agree(_) => Stance::Continue,
        Stance::Object(Some(target), reason) if target > seen => Stance::Object(None, reason),
        other => other,
    }
}

/// The latest contribution of each participant, if any.
pub fn latest(contributions: &[Contribution], participants: usize) -> Vec<Option<&Contribution>> {
    let mut latest = vec![None; participants];
    for contribution in contributions {
        if let Some(slot) = latest.get_mut(contribution.participant) {
            *slot = Some(contribution);
        }
    }
    latest
}

/// The proposal every participant currently endorses, if there is one.
pub fn agreement(contributions: &[Contribution], participants: usize) -> Option<usize> {
    if participants < 2 {
        return None;
    }
    let latest = latest(contributions, participants);
    if latest.iter().any(Option::is_none) {
        return None;
    }
    contributions
        .iter()
        .filter(|candidate| candidate.stance == Stance::Propose)
        .map(|candidate| candidate.label)
        .find(|proposal| {
            latest
                .iter()
                .flatten()
                .all(|current| match &current.stance {
                    Stance::Propose => current.label == *proposal,
                    Stance::Agree(target) => target == proposal,
                    _ => false,
                })
        })
}

/// Whether every participant's latest stance is `DONE` (discussion mode only).
pub fn all_done(contributions: &[Contribution], participants: usize) -> bool {
    let latest = latest(contributions, participants);
    !latest.is_empty()
        && latest
            .iter()
            .all(|current| current.is_some_and(|c| c.stance == Stance::Done))
}

/// Every participant's current position, for a run that ended without agreement.
pub fn positions(contributions: &[Contribution], names: &[String]) -> String {
    let latest = latest(contributions, names.len());
    names
        .iter()
        .zip(latest)
        .map(|(name, current)| match current {
            Some(current) => format!(
                "{name} {} (C{})",
                current.stance.describe(current.label),
                current.label
            ),
            None => format!("{name} has not contributed"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn normalize_mode(mode: &str) -> Option<&'static str> {
    match mode.trim() {
        "" | MODE_INDEPENDENT => Some(MODE_INDEPENDENT),
        MODE_DISCUSSION => Some(MODE_DISCUSSION),
        MODE_CONSENSUS => Some(MODE_CONSENSUS),
        _ => None,
    }
}

pub fn stance_rules(mode: &str) -> String {
    let done = if mode == MODE_DISCUSSION {
        "\n- `STANCE: DONE` — you have nothing further to add (the discussion ends when every participant is DONE)."
    } else {
        ""
    };
    let goal = if mode == MODE_CONSENSUS {
        "This is a consensus run: it succeeds only when every participant explicitly agrees to the same proposal label. Name concrete objections; do not agree to end the run."
    } else {
        "This is a discussion run: challenge weak claims, answer the others' questions, and converge when the evidence supports it."
    };
    format!(
        "{goal}\nContributions are immutable and labelled C1, C2, … in order. End your message with exactly one final line:\n\
- `STANCE: PROPOSE` — this message is your proposed conclusion; others agree to it by its label.\n\
- `STANCE: AGREE C<n>` — you accept proposal C<n> exactly as written (a later, changed proposal needs a new AGREE).\n\
- `STANCE: OBJECT C<n>: <reason>` — you object to proposal C<n>.\n\
- `STANCE: CONTINUE` — no position yet.{done}\n\
A missing or malformed stance counts as CONTINUE. The engine, not a participant, decides agreement: every participant's latest stance must endorse the same proposal."
    )
}
