use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::events::{now_ms, AgentPhase, AgentState, AgentStep, ShellEvent, ShellEvents, TabPatch};
use super::journal::{ActivityJournal, HumanActivityKind};
use crate::RuntimeOwnership;

pub const STEP_EVENTS_PER_SECOND: usize = 4;
pub const SUMMARY_CHARS: usize = 200;
const STEP_WINDOW: Duration = Duration::from_secs(1);

type ActiveBatches = Vec<(String, String, AgentState)>;

static ACTIVE: Mutex<ActiveBatches> = Mutex::new(Vec::new());

fn transition() -> MutexGuard<'static, ActiveBatches> {
    ACTIVE.lock().unwrap_or_else(|error| error.into_inner())
}

/// The chat whose batch `batch_id` is running now.
pub fn batch_chat(batch_id: &str) -> Option<String> {
    transition()
        .iter()
        .find(|(batch, _, _)| batch == batch_id)
        .map(|(_, _, agent)| agent.chat_id.clone())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentActor {
    pub chat_id: String,
    pub root_chat_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct StepRate(VecDeque<Instant>);

impl StepRate {
    pub fn admit(&mut self, now: Instant) -> bool {
        while self
            .0
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= STEP_WINDOW)
        {
            self.0.pop_front();
        }
        if self.0.len() >= STEP_EVENTS_PER_SECOND {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanActivitySummary {
    pub tab_id: String,
    pub kind: HumanActivityKind,
    pub count: usize,
    pub first_ms: u64,
    pub last_ms: u64,
}

pub fn summary_head(text: &str) -> &str {
    match text.char_indices().nth(SUMMARY_CHARS * 2) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

pub fn redact_summary(summary: &str) -> String {
    let redacted = crate::network::mask_text(summary_head(summary));
    match redacted.char_indices().nth(SUMMARY_CHARS) {
        Some((end, _)) => redacted[..end].to_string(),
        None => redacted,
    }
}

struct Batch {
    actor: AgentActor,
    batch_id: String,
    epoch: u64,
    since_ms: u64,
    tab: Option<(String, u64)>,
    touched: Vec<String>,
    step: Option<AgentStep>,
    rate: StepRate,
    started: bool,
    ended: bool,
}

impl Batch {
    fn new(actor: AgentActor, epoch: u64) -> Self {
        Self {
            actor,
            batch_id: uuid::Uuid::new_v4().simple().to_string(),
            epoch,
            since_ms: now_ms(),
            tab: None,
            touched: Vec::new(),
            step: None,
            rate: StepRate::default(),
            started: false,
            ended: false,
        }
    }

    fn agent(&self, since_ms: u64) -> AgentState {
        AgentState {
            chat_id: self.actor.chat_id.clone(),
            root_chat_id: self.actor.root_chat_id.clone(),
            batch_id: self.batch_id.clone(),
            since_ms,
            step: self.step.clone(),
        }
    }

    fn activity(
        &self,
        tab_id: &str,
        phase: AgentPhase,
        step: Option<AgentStep>,
        ok: Option<bool>,
    ) -> ShellEvent {
        ShellEvent::AgentActivity {
            tab_id: tab_id.to_owned(),
            chat_id: self.actor.chat_id.clone(),
            root_chat_id: self.actor.root_chat_id.clone(),
            batch_id: self.batch_id.clone(),
            phase,
            step,
            ok,
        }
    }

    fn patch(tab_id: &str, agent: Option<AgentState>) -> ShellEvent {
        ShellEvent::TabUpdated {
            tab_id: tab_id.to_owned(),
            patch: TabPatch {
                agent: Some(agent),
                ..TabPatch::default()
            },
        }
    }

    fn enter(&mut self, events: &ShellEvents, journal: &ActivityJournal, tab_id: &str) {
        if self.ended || self.tab.as_ref().is_some_and(|(tab, _)| tab == tab_id) {
            return;
        }
        let mut active = transition();
        if let Some((previous, _)) = self.tab.take() {
            self.release(&mut active, events, journal, &previous);
        }
        journal.start_agent(tab_id, &self.batch_id);
        let phase = if std::mem::replace(&mut self.started, true) {
            AgentPhase::Tab
        } else {
            AgentPhase::Start
        };
        let since_ms = now_ms();
        self.step = None;
        self.tab = Some((tab_id.to_owned(), since_ms));
        if !self.touched.iter().any(|touched| touched == tab_id) {
            self.touched.push(tab_id.to_owned());
        }
        let agent = self.agent(since_ms);
        active.retain(|(batch, _, _)| *batch != self.batch_id);
        active.push((self.batch_id.clone(), tab_id.to_owned(), agent.clone()));
        events.publish_in_epoch(self.epoch, self.activity(tab_id, phase, None, None));
        events.publish_in_epoch(self.epoch, Self::patch(tab_id, Some(agent)));
    }

    fn release(
        &self,
        active: &mut ActiveBatches,
        events: &ShellEvents,
        journal: &ActivityJournal,
        tab_id: &str,
    ) {
        journal.end_agent(tab_id, &self.batch_id);
        active.retain(|(batch, _, _)| *batch != self.batch_id);
        let remaining = journal
            .active_batches(tab_id)
            .iter()
            .rev()
            .find_map(|batch| {
                active
                    .iter()
                    .find(|(id, tab, _)| id == batch && tab == tab_id)
                    .map(|(_, _, agent)| agent.clone())
            });
        events.publish_in_epoch(self.epoch, Self::patch(tab_id, remaining));
    }

    fn step(
        &mut self,
        events: &ShellEvents,
        journal: &ActivityJournal,
        now: Instant,
        index: usize,
        action: &str,
        summary: &str,
    ) {
        let Some((tab_id, since_ms)) = self.tab.clone().filter(|_| !self.ended) else {
            return;
        };
        let step = AgentStep {
            index,
            action: action.to_owned(),
            summary: redact_summary(summary),
        };
        self.step = Some(step.clone());
        let mut active = transition();
        let agent = self.agent(since_ms);
        if let Some(entry) = active
            .iter_mut()
            .find(|(batch, _, _)| *batch == self.batch_id)
        {
            entry.2 = agent.clone();
        }
        if journal.active_batches(&tab_id).last() == Some(&self.batch_id) {
            events.publish_in_epoch(self.epoch, Self::patch(&tab_id, Some(agent)));
        }
        if self.rate.admit(now) {
            events.publish_in_epoch(
                self.epoch,
                self.activity(&tab_id, AgentPhase::Step, Some(step), None),
            );
        }
    }

    fn end(&mut self, events: &ShellEvents, journal: &ActivityJournal, ok: bool) {
        if std::mem::replace(&mut self.ended, true) {
            return;
        }
        let Some((tab_id, _)) = self.tab.take() else {
            return;
        };
        let mut active = transition();
        events.publish_in_epoch(
            self.epoch,
            self.activity(&tab_id, AgentPhase::End, None, Some(ok)),
        );
        self.release(&mut active, events, journal, &tab_id);
    }

    fn human_activity(&self, journal: &ActivityJournal) -> Vec<HumanActivitySummary> {
        let mut summaries: Vec<HumanActivitySummary> = Vec::new();
        for tab_id in &self.touched {
            let start = summaries.len();
            for activity in journal.human_since(tab_id, self.since_ms) {
                match summaries[start..]
                    .iter_mut()
                    .find(|summary| summary.kind == activity.kind)
                {
                    Some(summary) => {
                        summary.count += activity.count as usize;
                        summary.first_ms = summary.first_ms.min(activity.at_ms);
                        summary.last_ms = summary.last_ms.max(activity.last_ms);
                    }
                    None => summaries.push(HumanActivitySummary {
                        tab_id: tab_id.clone(),
                        kind: activity.kind,
                        count: activity.count as usize,
                        first_ms: activity.at_ms,
                        last_ms: activity.last_ms,
                    }),
                }
            }
        }
        summaries
    }
}

pub struct BatchActivity {
    ownership: Arc<RuntimeOwnership>,
    batch: Batch,
}

impl BatchActivity {
    pub fn begin(ownership: &Arc<RuntimeOwnership>, epoch: u64, actor: AgentActor) -> Option<Self> {
        ownership.shell_events()?;
        Some(Self {
            ownership: ownership.clone(),
            batch: Batch::new(actor, epoch),
        })
    }

    pub fn enter(&mut self, tab_id: &str) {
        if let Some(events) = self.ownership.shell_events() {
            self.batch
                .enter(events, self.ownership.shell_journal(), tab_id);
        }
    }

    pub fn step(&mut self, index: usize, action: &str, summary: &str) {
        if let Some(events) = self.ownership.shell_events() {
            self.batch.step(
                events,
                self.ownership.shell_journal(),
                Instant::now(),
                index,
                action,
                summary,
            );
        }
    }

    pub fn end(&mut self, ok: bool) {
        if let Some(events) = self.ownership.shell_events() {
            self.batch.end(events, self.ownership.shell_journal(), ok);
        }
    }

    pub fn human_activity(&self) -> Vec<HumanActivitySummary> {
        self.batch.human_activity(self.ownership.shell_journal())
    }
}

impl Drop for BatchActivity {
    fn drop(&mut self) {
        self.end(false);
    }
}

#[cfg(test)]
mod tests {
    use super::super::events::{CreationInitiator, Cursor, Disposition, Read, TabState};
    use super::*;

    fn actor(chat: &str) -> AgentActor {
        AgentActor {
            chat_id: chat.to_owned(),
            root_chat_id: Some(format!("{chat}-root")),
        }
    }

    fn hub_with(tabs: &[&str]) -> ShellEvents {
        let hub = ShellEvents::new("r1", 3);
        for tab in tabs {
            hub.publish(ShellEvent::TabCreated {
                tab: TabState::new(*tab),
                opener_tab_id: None,
                disposition: Disposition::Foreground,
                initiator: CreationInitiator::Agent,
            });
        }
        hub
    }

    type Phase = (String, AgentPhase, Option<usize>, Option<bool>);

    fn phases(hub: &ShellEvents, cursor: &mut Cursor) -> Vec<Phase> {
        let mut seen = Vec::new();
        while let Read::Event(envelope) = hub.next(cursor) {
            if let ShellEvent::AgentActivity {
                tab_id,
                phase,
                step,
                ok,
                ..
            } = &*envelope.event
            {
                seen.push((tab_id.clone(), *phase, step.as_ref().map(|s| s.index), *ok));
            }
        }
        seen
    }

    fn phase(tab: &str, phase: AgentPhase, step: Option<usize>, ok: Option<bool>) -> Phase {
        (tab.to_owned(), phase, step, ok)
    }

    #[test]
    fn a_batch_announces_start_steps_tab_and_end_and_mirrors_them_in_tab_state() {
        let hub = hub_with(&["t1", "t2"]);
        let journal = ActivityJournal::default();
        let (mut cursor, _) = hub.begin(None);
        let mut batch = Batch::new(actor("chat-a"), 3);
        batch.enter(&hub, &journal, "t1");
        assert!(journal.agent_active("t1"));
        let agent = hub.tab("t1").unwrap().agent.unwrap();
        assert_eq!(agent.chat_id, "chat-a");
        assert_eq!(agent.root_chat_id.as_deref(), Some("chat-a-root"));
        assert_eq!(agent.batch_id, batch.batch_id);
        assert_eq!(agent.step, None);

        let now = Instant::now();
        batch.step(&hub, &journal, now, 0, "click", "click button \"Submit\"");
        let step = hub.tab("t1").unwrap().agent.unwrap().step.unwrap();
        assert_eq!(
            (step.index, step.action.as_str(), step.summary.as_str()),
            (0, "click", "click button \"Submit\"")
        );

        batch.enter(&hub, &journal, "t2");
        assert!(!journal.agent_active("t1"));
        assert!(journal.agent_active("t2"));
        assert_eq!(hub.tab("t1").unwrap().agent, None);
        assert_eq!(hub.tab("t2").unwrap().agent.unwrap().step, None);
        batch.step(
            &hub,
            &journal,
            now,
            1,
            "navigate",
            "navigate https://example.com/",
        );
        batch.end(&hub, &journal, true);
        assert!(!journal.agent_active("t2"));
        assert_eq!(hub.tab("t2").unwrap().agent, None);

        assert_eq!(
            phases(&hub, &mut cursor),
            [
                phase("t1", AgentPhase::Start, None, None),
                phase("t1", AgentPhase::Step, Some(0), None),
                phase("t2", AgentPhase::Tab, None, None),
                phase("t2", AgentPhase::Step, Some(1), None),
                phase("t2", AgentPhase::End, None, Some(true)),
            ]
        );
        batch.end(&hub, &journal, false);
        batch.step(&hub, &journal, now, 2, "click", "late");
        batch.enter(&hub, &journal, "t1");
        assert!(
            phases(&hub, &mut cursor).is_empty(),
            "an ended batch stays silent"
        );
        assert!(!journal.agent_active("t1"));
    }

    #[test]
    fn step_rate_admits_at_most_four_events_in_any_sliding_second() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut rate = StepRate::default();
        let admitted = [
            0, 10, 20, 30, 40, 999, 1000, 1005, 1010, 1020, 1030, 1999, 2000,
        ]
        .map(|ms| (ms, rate.admit(at(ms))));
        assert_eq!(
            admitted,
            [
                (0, true),
                (10, true),
                (20, true),
                (30, true),
                (40, false),
                (999, false),
                (1000, true),
                (1005, false),
                (1010, true),
                (1020, true),
                (1030, true),
                (1999, false),
                (2000, true),
            ]
        );
    }

    #[test]
    fn step_events_are_rate_limited_but_tab_state_keeps_the_latest_step() {
        let hub = hub_with(&["t1"]);
        let journal = ActivityJournal::default();
        let (mut cursor, _) = hub.begin(None);
        let mut batch = Batch::new(actor("chat-a"), 3);
        batch.enter(&hub, &journal, "t1");
        let now = Instant::now();
        for index in 0..10 {
            batch.step(
                &hub,
                &journal,
                now + Duration::from_millis(index as u64 * 10),
                index,
                "click",
                "click",
            );
        }
        assert_eq!(hub.tab("t1").unwrap().agent.unwrap().step.unwrap().index, 9);
        batch.step(
            &hub,
            &journal,
            now + Duration::from_secs(1),
            10,
            "click",
            "click",
        );
        let steps = phases(&hub, &mut cursor)
            .into_iter()
            .filter(|(_, phase, ..)| *phase == AgentPhase::Step)
            .map(|(_, _, index, _)| index.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(steps, [0, 1, 2, 3, 10]);
    }

    #[test]
    fn an_older_batch_ending_does_not_clear_a_newer_batch_on_the_same_tab() {
        let hub = hub_with(&["t1"]);
        let journal = ActivityJournal::default();
        let mut older = Batch::new(actor("chat-a"), 3);
        let mut newer = Batch::new(actor("chat-b"), 3);
        older.enter(&hub, &journal, "t1");
        newer.enter(&hub, &journal, "t1");
        older.end(&hub, &journal, true);
        assert!(journal.agent_active("t1"));
        let agent = hub.tab("t1").unwrap().agent.unwrap();
        assert_eq!(
            (agent.chat_id.as_str(), agent.batch_id),
            ("chat-b", newer.batch_id.clone())
        );
        newer.end(&hub, &journal, false);
        assert!(!journal.agent_active("t1"));
        assert_eq!(hub.tab("t1").unwrap().agent, None);
    }

    #[test]
    fn a_newer_batch_ending_first_leaves_the_older_batch_on_the_tab() {
        let hub = hub_with(&["t1"]);
        let journal = ActivityJournal::default();
        let mut older = Batch::new(actor("chat-a"), 3);
        let mut newer = Batch::new(actor("chat-b"), 3);
        older.enter(&hub, &journal, "t1");
        newer.enter(&hub, &journal, "t1");
        assert_eq!(
            hub.tab("t1").unwrap().agent.unwrap().batch_id,
            newer.batch_id
        );
        newer.end(&hub, &journal, true);
        assert!(journal.agent_active("t1"), "the older batch still runs");
        let agent = hub.tab("t1").unwrap().agent.unwrap();
        assert_eq!(
            (agent.chat_id.as_str(), agent.batch_id.as_str()),
            ("chat-a", older.batch_id.as_str())
        );
        older.step(&hub, &journal, Instant::now(), 4, "click", "click #save");
        assert_eq!(hub.tab("t1").unwrap().agent.unwrap().step.unwrap().index, 4);
        older.end(&hub, &journal, true);
        assert!(!journal.agent_active("t1"));
        assert_eq!(hub.tab("t1").unwrap().agent, None);
    }

    #[test]
    fn human_activity_reports_kinds_and_times_of_touched_tabs_since_the_batch_began() {
        let journal = ActivityJournal::default();
        journal.record_human("t1", HumanActivityKind::Pointer);
        let hub = hub_with(&["t1", "t2", "t3"]);
        let mut batch = Batch::new(actor("chat-a"), 3);
        batch.since_ms = journal.human_since("t1", 0)[0].at_ms + 1;
        while now_ms() < batch.since_ms {
            std::thread::sleep(Duration::from_millis(1));
        }
        batch.enter(&hub, &journal, "t1");
        journal.record_human("t1", HumanActivityKind::Navigate);
        journal.record_human("t1", HumanActivityKind::Key);
        journal.record_human("t1", HumanActivityKind::Navigate);
        journal.record_human("t3", HumanActivityKind::Navigate);
        batch.enter(&hub, &journal, "t2");
        journal.record_human("t2", HumanActivityKind::Zoom);

        let summary = batch.human_activity(&journal);
        let kinds = summary
            .iter()
            .map(|entry| (entry.tab_id.as_str(), entry.kind, entry.count))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                ("t1", HumanActivityKind::Navigate, 2),
                ("t1", HumanActivityKind::Key, 1),
                ("t2", HumanActivityKind::Zoom, 1),
            ]
        );
        assert!(summary
            .iter()
            .all(|entry| batch.since_ms <= entry.first_ms && entry.first_ms <= entry.last_ms));
    }

    #[test]
    fn step_summaries_are_redacted_and_capped() {
        let hub = hub_with(&["t1"]);
        let journal = ActivityJournal::default();
        let mut batch = Batch::new(actor("chat-a"), 3);
        batch.enter(&hub, &journal, "t1");
        let summary = format!(
            "navigate https://example.com/?token=hunter2 {}",
            "é".repeat(400)
        );
        batch.step(&hub, &journal, Instant::now(), 0, "navigate", &summary);
        let step = hub.tab("t1").unwrap().agent.unwrap().step.unwrap();
        assert!(!step.summary.contains("hunter2"), "{}", step.summary);
        assert!(
            step.summary
                .starts_with("navigate https://example.com/?[REDACTED]"),
            "{}",
            step.summary
        );
        assert_eq!(step.summary.chars().count(), SUMMARY_CHARS);
    }

    #[test]
    fn a_batch_of_a_replaced_connection_publishes_nothing() {
        let hub = hub_with(&["t1"]);
        hub.reset_epoch(4);
        let (mut cursor, _) = hub.begin(None);
        let journal = ActivityJournal::default();
        let mut batch = Batch::new(actor("chat-a"), 3);
        batch.enter(&hub, &journal, "t1");
        batch.step(&hub, &journal, Instant::now(), 0, "click", "click");
        batch.end(&hub, &journal, true);
        assert!(matches!(hub.next(&mut cursor), Read::Waiting));
        assert!(!journal.agent_active("t1"));
    }
}
