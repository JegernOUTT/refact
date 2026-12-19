//! Orchestration of one thread run over a [`Backend`]: parallel first
//! answers, sequential discussion turns, deterministic agreement and limits.

use std::sync::Arc;

use crate::call_validation::ChatMessage;
use crate::chat::collaboration::types::{
    Actor, Reply, MODE_CONSENSUS, MODE_DISCUSSION, MODE_INDEPENDENT,
};

use super::protocol::{self, Contribution, Stance};
use super::registry::{self, Backend, RunChange, RunControl, TurnOutcome, TurnRequest};

/// One participant of a run.
#[derive(Clone, Debug)]
pub(super) struct Seat {
    pub actor: Actor,
    pub model: String,
    /// Frozen main history plus the brief, exactly as the participant first sees it.
    pub base: Vec<ChatMessage>,
}

#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub app_key: usize,
    pub run_id: String,
    pub mode: String,
    pub turn_cap: u32,
    pub seats: Vec<Seat>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum End {
    Completed(String),
    Limited(String),
    Failed(String),
    /// Cancelled, shut down, or the run became terminal elsewhere: the runner
    /// writes nothing further for it.
    Stopped,
}

#[derive(Default)]
struct State {
    turns: u32,
    contributions: Vec<Contribution>,
    transcript: Vec<(usize, String, String)>,
    participant_turns: Vec<u32>,
}

pub(super) fn run_slug(run_id: &str) -> String {
    run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect()
}

pub(super) fn fork_chat_id(run_id: &str, participant: usize, turn: u32) -> String {
    format!(
        "{}{}-p{participant}-t{turn}",
        protocol::FORK_CHAT_PREFIX,
        run_slug(run_id)
    )
}

pub(super) fn participant_actor(run_id: &str, participant: usize, model: &str) -> Actor {
    let short = model.rsplit('/').next().unwrap_or(model);
    Actor::agent(
        format!("{}{run_id}:p{participant}", protocol::PARTICIPANT_PREFIX),
        format!("{short} #{}", participant + 1),
    )
}

fn label(seat: &Seat) -> String {
    format!("{} ({})", seat.actor.name, seat.model)
}

fn slot(plan: &Plan, participant: usize, status: &str, fork: Option<&str>) {
    registry::with(|r| {
        if let Some(previous) = r
            .entry(plan.app_key, &plan.run_id)
            .and_then(|entry| entry.slots.get_mut(participant))
            .and_then(|slot| {
                slot.status = status.to_string();
                if fork.is_none() {
                    slot.activity = None;
                }
                std::mem::replace(&mut slot.fork_chat_id, fork.map(str::to_string))
            })
        {
            r.unregister_fork(&previous);
        }
        // Only reserved fork ids ever confer a participant identity.
        if let Some(fork) = fork.filter(|fork| super::is_fork(fork)) {
            if r.entry(plan.app_key, &plan.run_id).is_some() {
                r.forks
                    .insert(fork.to_string(), (plan.run_id.clone(), participant));
            }
        }
    });
    crate::coordination::catalog_cache::invalidate_sources();
}

fn next_request(
    plan: &Plan,
    state: &mut State,
    participant: usize,
    messages: Vec<ChatMessage>,
) -> TurnRequest {
    if state.participant_turns.len() < plan.seats.len() {
        state.participant_turns.resize(plan.seats.len(), 0);
    }
    state.participant_turns[participant] += 1;
    let fork = fork_chat_id(
        &plan.run_id,
        participant,
        state.participant_turns[participant],
    );
    slot(plan, participant, "running", Some(&fork));
    TurnRequest {
        participant,
        fork_chat_id: fork,
        messages,
    }
}

/// Publish one answer; `seen` is the highest contribution label its author read.
async fn publish(
    plan: &Plan,
    backend: &Arc<dyn Backend>,
    control: &RunControl,
    state: &mut State,
    participant: usize,
    text: String,
    seen: usize,
) -> Result<usize, End> {
    if control.aborted() {
        return Err(End::Stopped);
    }
    match backend.requester_allowed().await {
        Ok(true) => {}
        Ok(false) => return Err(End::Failed(
            "The person who asked no longer has access to this chat; the answer was not published."
                .into(),
        )),
        Err(error) => {
            return Err(End::Failed(format!(
                "Could not confirm the asker's access before publishing: {error}"
            )))
        }
    }
    if control.aborted() {
        return Err(End::Stopped);
    }
    let seat = &plan.seats[participant];
    let label_no = state.contributions.len() + 1;
    let reply = Reply {
        id: format!("{}-c{label_no}", plan.run_id),
        author: seat.actor.clone(),
        body: text.clone(),
        created_at_ms: super::now_ms(),
        mentions: Vec::new(),
        ask: None,
        run_id: Some(plan.run_id.clone()),
    };
    let change = RunChange {
        turns: Some(state.turns + 1),
        reply: Some(reply),
        ..Default::default()
    };
    if let Err(error) = backend.commit(change).await {
        return Err(if registry::is_terminal_conflict(&error) {
            End::Stopped
        } else {
            End::Failed(format!(
                "Publishing {}'s answer failed: {error}",
                seat.actor.name
            ))
        });
    }
    state.turns += 1;
    let stance = if plan.mode == MODE_INDEPENDENT {
        Stance::Continue
    } else {
        protocol::admit(protocol::parse_stance(&text), seen, &state.contributions)
    };
    state.contributions.push(Contribution {
        label: label_no,
        participant,
        stance,
    });
    state.transcript.push((label_no, label(seat), text));
    Ok(label_no)
}

fn outcome_end(seat: &Seat, outcome: TurnOutcome) -> Option<End> {
    match outcome {
        TurnOutcome::Answer(_) | TurnOutcome::Aborted => None,
        TurnOutcome::NoAnswer(message) => Some(End::Limited(format!(
            "{} stopped without a final answer: {message}",
            seat.actor.name
        ))),
        TurnOutcome::ContextLimit(message) => Some(End::Limited(format!(
            "{} reached the model context limit: {message}",
            seat.actor.name
        ))),
        TurnOutcome::Failed(message) => Some(End::Failed(format!(
            "{} failed: {message}",
            seat.actor.name
        ))),
    }
}

fn names(plan: &Plan) -> Vec<String> {
    plan.seats
        .iter()
        .map(|seat| seat.actor.name.clone())
        .collect()
}

/// First answers, in parallel and blind to each other. Any failure aborts and
/// drains the peers before the run ends.
async fn first_round(
    plan: &Arc<Plan>,
    backend: &Arc<dyn Backend>,
    control: &RunControl,
    state: &mut State,
) -> Option<End> {
    let count = plan.seats.len().min(plan.turn_cap as usize);
    let mut set = tokio::task::JoinSet::new();
    for participant in 0..count {
        let request = next_request(
            plan,
            state,
            participant,
            plan.seats[participant].base.clone(),
        );
        let backend = backend.clone();
        set.spawn(async move { (participant, backend.contribute(request).await) });
    }
    let mut failure: Option<End> = None;
    while let Some(joined) = set.join_next().await {
        let (participant, outcome) = match joined {
            Ok(done) => done,
            Err(error) => {
                if failure.is_none() {
                    failure = Some(End::Failed(format!(
                        "a participant task ended abnormally: {error}"
                    )));
                }
                control.abort();
                continue;
            }
        };
        let finished = if plan.mode == MODE_INDEPENDENT || plan.seats.len() < 2 {
            "done"
        } else {
            "idle"
        };
        slot(plan, participant, finished, None);
        if failure.is_some() || control.aborted() {
            continue;
        }
        let seat = &plan.seats[participant];
        match outcome {
            TurnOutcome::Answer(text) => {
                if let Err(end) = publish(plan, backend, control, state, participant, text, 0).await
                {
                    failure = Some(end);
                    control.abort();
                }
            }
            other => {
                if let Some(end) = outcome_end(seat, other) {
                    failure = Some(end);
                    control.abort();
                }
            }
        }
    }
    failure.or_else(|| control.aborted().then_some(End::Stopped))
}

pub(super) async fn drive(plan: Arc<Plan>, backend: Arc<dyn Backend>, control: RunControl) -> End {
    let mut state = State::default();
    if plan.seats.is_empty() {
        return End::Failed("the run has no participants".into());
    }
    if let Some(end) = first_round(&plan, &backend, &control, &mut state).await {
        return end;
    }
    let n = plan.seats.len();
    if plan.mode == MODE_INDEPENDENT || n < 2 {
        if state.contributions.len() < n {
            return End::Limited(format!(
                "Turn cap of {} reached after {} of {n} answers.",
                plan.turn_cap,
                state.contributions.len()
            ));
        }
        return End::Completed(if n == 1 {
            "Answered.".to_string()
        } else {
            format!("All {n} participants answered independently.")
        });
    }
    let mut next = 0usize;
    loop {
        if let Some(proposal) = protocol::agreement(&state.contributions, n) {
            return End::Completed(format!(
                "Agreement: all {n} participants endorse C{proposal} after {} contribution(s).",
                state.turns
            ));
        }
        if plan.mode == MODE_DISCUSSION && protocol::all_done(&state.contributions, n) {
            return End::Completed(format!(
                "Discussion ended without agreement. Positions: {}",
                protocol::positions(&state.contributions, &names(&plan))
            ));
        }
        if state.turns >= plan.turn_cap {
            return End::Limited(format!(
                "Turn cap of {} reached without agreement. Positions: {}",
                plan.turn_cap,
                protocol::positions(&state.contributions, &names(&plan))
            ));
        }
        if control.aborted() {
            return End::Stopped;
        }
        let participant = next % n;
        next += 1;
        let seat = &plan.seats[participant];
        let mut messages = seat.base.clone();
        messages.push(super::context::discussion_turn(
            &state.transcript,
            &seat.actor.name,
            &plan.mode,
            state.turns,
            plan.turn_cap,
        ));
        let seen = state.contributions.len();
        let request = next_request(&plan, &mut state, participant, messages);
        let outcome = backend.contribute(request).await;
        slot(&plan, participant, "idle", None);
        if control.aborted() {
            return End::Stopped;
        }
        match outcome {
            TurnOutcome::Answer(text) => {
                if let Err(end) = publish(
                    &plan,
                    &backend,
                    &control,
                    &mut state,
                    participant,
                    text,
                    seen,
                )
                .await
                {
                    control.abort();
                    return end;
                }
            }
            other => {
                if let Some(end) = outcome_end(seat, other) {
                    control.abort();
                    return end;
                }
                return End::Stopped;
            }
        }
    }
}

#[allow(dead_code)]
pub(super) fn is_discussion(mode: &str) -> bool {
    matches!(mode, MODE_DISCUSSION | MODE_CONSENSUS)
}
