//! What the client lends to the chat: its MCP servers, and folders with skills.
//!
//! Each server has a lease of its own, so that a slow one keeps nobody waiting for the others.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use futures::future::{join_all, BoxFuture};
use futures::{FutureExt, TryFutureExt};
use tokio::time::Instant;

use super::session::{after, Event, Link, Session};
use super::CLOSE_TIMEOUT;
use crate::backend::BackendError;
use crate::components::mcp::{AirCli, McpLease, McpServer, McpStatus};
use crate::update::Severity;

/// A prompt that waits this long says what it waits for.
pub(super) const SAY_AFTER: Duration = Duration::from_secs(3);
/// Then it goes on without what is missing.
const WAIT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Loans {
    servers: Vec<ServerLoan>,
    skills: SkillLoan,
    /// The wait of the prompts that are held, and since when.
    wait: Option<(u64, Instant)>,
    /// How long they had waited before an interruption.
    waited: Duration,
    /// A request did not reach Refact, which was looked for then. That happens once for an opening
    /// or a prompt.
    pub(super) looked: bool,
    /// What went wrong. It is told once, until the session is opened again.
    complaints: HashSet<String>,
}

struct ServerLoan {
    /// Of the last request about it.
    serial: u64,
    server: McpServer,
    state: LoanState,
    /// Prompts do not wait for it any more.
    given_up: bool,
}

enum LoanState {
    /// With the lease when the engine had it once.
    Starting(Option<McpLease>),
    Lent(McpLease),
    /// Refact does not run. It is asked again when the chat's stream comes back.
    Unsent,
    Failed,
}

impl LoanState {
    fn into_lease(self) -> Option<McpLease> {
        match self {
            Self::Starting(lease) => lease,
            Self::Lent(lease) => Some(lease),
            Self::Unsent | Self::Failed => None,
        }
    }
}

#[derive(Default)]
struct SkillLoan {
    roots: Vec<PathBuf>,
    lease: Option<McpLease>,
    /// The request that tells the engine about them.
    asked: Option<u64>,
    given_up: bool,
    failed: bool,
}

impl SkillLoan {
    /// Without folders, it is only about what Air gives to commands.
    fn name(&self) -> &'static str {
        match self.roots[..] {
            [] => "editor's commands",
            _ => "editor's skills",
        }
    }
}

impl Loans {
    pub(super) fn a_server_starts(&self) -> bool {
        let mut servers = self.servers.iter();
        servers.any(|loan| matches!(loan.state, LoanState::Starting(_) | LoanState::Unsent))
    }

    /// What a prompt has to wait for, in words.
    fn missing(&self) -> Option<String> {
        let servers: Vec<_> = self
            .servers
            .iter()
            .filter(|loan| matches!(loan.state, LoanState::Starting(_)) && !loan.given_up)
            .map(|loan| loan.server.name())
            .collect();
        let mut missing = match servers[..] {
            [] => Vec::new(),
            [name] => vec![format!("the MCP server {name}")],
            _ => vec![format!("the MCP servers {}", servers.join(", "))],
        };
        if self.skills.asked.is_some() && !self.skills.given_up {
            missing.push(format!("the {}", self.skills.name()));
        }
        (!missing.is_empty()).then(|| missing.join(" and "))
    }

    /// Whether an engine that restarted has to get anything again.
    fn are_needed(&self) -> bool {
        let skills = &self.skills;
        let mut servers = self.servers.iter();
        skills.lease.is_some()
            || skills.asked.is_some()
            || skills.failed
            || servers.any(|loan| !matches!(loan.state, LoanState::Failed))
    }

    fn give_up(&mut self) {
        for loan in &mut self.servers {
            loan.given_up = true;
        }
        self.skills.given_up = true;
    }
}

impl Session {
    pub(super) fn has_all_loans(&self) -> bool {
        self.loans.missing().is_none()
    }

    /// After an interruption another engine may answer before the chat's stream is back.
    pub(super) fn may_lack_loans(&self) -> bool {
        self.is_interrupted() && self.loans.are_needed()
    }

    /// Takes these servers instead of the former ones. Without folders, the former ones stay.
    pub(super) fn lend(&mut self, servers: Vec<McpServer>, skill_roots: Option<Vec<PathBuf>>) {
        // What Air gives to commands goes with the skills, also when there are none.
        let goes_along = || (!self.air_cli().is_empty()).then(|| self.loans.skills.roots.clone());
        let skill_roots = skill_roots.or_else(goes_along);
        self.loans.complaints.clear();
        self.loans.looked = false;
        self.chat
            .set_lent_servers(servers.iter().map(McpServer::name));
        let mut former = std::mem::take(&mut self.loans.servers);
        for server in servers {
            let kept = former.iter().position(|loan| {
                let is_lost = matches!(loan.state, LoanState::Unsent | LoanState::Failed);
                loan.server == server && !is_lost
            });
            let loan = match kept {
                Some(index) => former.remove(index),
                None => self.start_server(server),
            };
            self.loans.servers.push(loan);
        }
        for lease in former
            .into_iter()
            .filter_map(|loan| loan.state.into_lease())
        {
            self.release(lease);
        }
        if let Some(roots) = skill_roots {
            self.lend_skills(roots);
        }
        // Prompts may have waited for one that is not lent any more.
        self.loans_changed();
    }

    /// An engine that restarted has forgotten what the client lends. Prompts wait until it has that
    /// again, as they did the first time.
    pub(super) fn confirm_loans(&mut self) {
        let mut servers = std::mem::take(&mut self.loans.servers);
        for loan in &mut servers {
            let lease = match std::mem::replace(&mut loan.state, LoanState::Failed) {
                LoanState::Lent(lease) => lease,
                LoanState::Unsent => {
                    *loan = self.start_server(loan.server.clone());
                    continue;
                }
                state => {
                    loan.state = state;
                    continue;
                }
            };
            let serial = self.next_serial();
            let confirmed = lease.confirm(vec![loan.server.clone()]);
            let confirmed = confirmed.map(move |result| Event::Lent {
                serial,
                result: result.map(|statuses| (None, statuses)),
            });
            self.jobs.push(confirmed.boxed());
            loan.serial = serial;
            loan.state = LoanState::Starting(Some(lease));
            loan.given_up = false;
        }
        self.loans.servers = servers;

        if self.loans.skills.failed {
            self.ask_for_skills();
        }
        let serial = self.next_serial();
        let skills = &mut self.loans.skills;
        if let (Some(lease), None) = (&skills.lease, skills.asked) {
            let confirmed = lease.confirm(Vec::new());
            let confirmed = confirmed.map(move |result| Event::SkillsLent {
                serial,
                result: result.map(|_| None),
            });
            self.jobs.push(confirmed.boxed());
            skills.asked = Some(serial);
            skills.given_up = false;
        }
    }

    fn start_server(&mut self, server: McpServer) -> ServerLoan {
        let serial = self.next_serial();
        let lease = self.lease(vec![server.clone()], Vec::new());
        self.jobs.push(
            lease
                .map(move |result| Event::Lent {
                    serial,
                    result: result.map(|(lease, statuses)| (Some(lease), statuses)),
                })
                .boxed(),
        );
        ServerLoan {
            serial,
            server,
            state: LoanState::Starting(None),
            given_up: false,
        }
    }

    fn lease(
        &self,
        servers: Vec<McpServer>,
        skill_roots: Vec<PathBuf>,
    ) -> BoxFuture<'static, Result<(McpLease, Vec<McpStatus>), BackendError>> {
        let engine = self.engine.clone();
        let chat = self.id.chat_id().to_owned();
        let cwd = self.workspace.cwd.clone();
        let client = self.client.features().client_name.clone();
        let air_cli = match servers[..] {
            [] => self.air_cli(),
            _ => AirCli::default(),
        };
        async move {
            McpLease::attach(engine, &chat, &cwd, &client, servers, skill_roots, air_cli).await
        }
        .boxed()
    }

    /// Nothing for other clients, even if one was started from Air.
    fn air_cli(&self) -> AirCli {
        let is_air = self.client.features().is_air();
        is_air.then(AirCli::of_this_process).unwrap_or_default()
    }

    pub(super) fn lend_skills(&mut self, roots: Vec<PathBuf>) {
        let skills = &self.loans.skills;
        let is_asked = skills.lease.is_some() || skills.asked.is_some();
        let is_done = (is_asked || self.has_nothing_for(&roots)) && !skills.failed;
        if skills.roots == roots && is_done {
            return;
        }
        self.loans.skills.roots = roots;
        self.ask_for_skills();
        self.loans_changed();
    }

    /// Neither folders with skills nor anything for commands.
    fn has_nothing_for(&self, roots: &[PathBuf]) -> bool {
        roots.is_empty() && self.air_cli().is_empty()
    }

    fn ask_for_skills(&mut self) {
        let serial = self.next_serial();
        let roots = self.loans.skills.roots.clone();
        let asked = match &self.loans.skills.lease {
            Some(lease) => Some(lease.set_skill_roots(roots).map_ok(|()| None).boxed()),
            None if self.has_nothing_for(&roots) => None,
            None => {
                let lease = self.lease(Vec::new(), roots);
                Some(lease.map_ok(|(lease, _)| Some(lease)).boxed())
            }
        };
        let skills = &mut self.loans.skills;
        skills.asked = asked.is_some().then_some(serial);
        skills.given_up = false;
        skills.failed = false;
        if let Some(asked) = asked {
            self.jobs.push(
                asked
                    .map(move |result| Event::SkillsLent {
                        serial,
                        result,
                    })
                    .boxed(),
            );
        }
    }

    pub(super) fn on_lent(
        &mut self,
        serial: u64,
        result: Result<(Option<McpLease>, Vec<McpStatus>), BackendError>,
    ) {
        let mut servers = self.loans.servers.iter_mut();
        let Some(loan) = servers.find(|loan| loan.serial == serial) else {
            if let Ok((Some(lease), _)) = result {
                self.release(lease);
            }
            return;
        };
        let name = loan.server.name().to_owned();
        let known = std::mem::replace(&mut loan.state, LoanState::Failed).into_lease();
        match result {
            Ok((lease, statuses)) => {
                let failed = statuses.into_iter().find_map(|status| status.result.err());
                match (lease.or(known), failed) {
                    (Some(lease), None) => {
                        loan.state = LoanState::Lent(lease);
                        if loan.given_up {
                            let text = format!("The MCP server {name} is available now");
                            self.notice(Severity::Info, text);
                        }
                    }
                    (lease, failed) => {
                        if let Some(lease) = lease {
                            self.release(lease);
                        }
                        let reason = failed.unwrap_or_else(|| "it did not start".into());
                        self.complain(format!("MCP server {name}: {reason}"));
                    }
                }
            }
            Err(error) => {
                loan.state = match known {
                    // It is tried again with its next renewal.
                    Some(lease) => LoanState::Lent(lease),
                    None if matches!(error, BackendError::NotSent(_)) => LoanState::Unsent,
                    None => LoanState::Failed,
                };
                // The same for every server, so it names none.
                self.not_lent("The editor's MCP servers", &error);
            }
        }
        self.loans_changed();
    }

    pub(super) fn on_skills_lent(
        &mut self,
        serial: u64,
        result: Result<Option<McpLease>, BackendError>,
    ) {
        let skills = &mut self.loans.skills;
        if skills.asked != Some(serial) {
            if let Ok(Some(lease)) = result {
                self.release(lease);
            }
            return;
        }
        skills.asked = None;
        match result {
            Ok(lease) => {
                skills.lease = lease.or(skills.lease.take());
                self.ask_for_lent_skills();
            }
            Err(error) => {
                // The next prompt tries it again.
                skills.failed = true;
                let name = skills.name();
                self.not_lent(&format!("The {name}"), &error);
            }
        }
        self.loans_changed();
    }

    fn loans_changed(&mut self) {
        if let Some(opening) = &mut self.opening {
            opening.waits_for_servers &= self.loans.a_server_starts();
        }
        self.send_held_prompts();
    }

    /// Nothing is wrong yet if Refact only has to start.
    fn not_lent(&mut self, what: &str, error: &BackendError) {
        if matches!(error, BackendError::NotSent(_)) {
            if !self.is_interrupted() && !self.loans.looked {
                self.look_for_refact();
                self.loans.looked = self.is_interrupted();
            }
            if self.is_interrupted() {
                return;
            }
        }
        self.complain(format!("{what} are not available: {error}"));
    }

    fn complain(&mut self, text: String) {
        if !self.loans.complaints.insert(text.clone()) {
            return;
        }
        match &mut self.opening {
            Some(opening) => opening.notices.push(text),
            None => self.notice(Severity::Warning, text),
        }
    }

    /// Prompts wait for loans for a limited time, which counts while the chat is there. After an
    /// interruption they wait at least a moment, for what was lent before to be confirmed.
    pub(super) fn limit_wait(&mut self) {
        let waits = self.link == Link::Up && self.holds_work() && !self.has_all_loans();
        if !waits || self.loans.wait.is_some() {
            return;
        }
        let serial = self.next_serial();
        self.loans.wait = Some((serial, Instant::now()));
        let waited = self.loans.waited;
        if waited < SAY_AFTER {
            let late = Event::LoansLate(serial);
            self.jobs.push(after(SAY_AFTER - waited, late));
        }
        let left = WAIT.saturating_sub(waited).max(SAY_AFTER);
        self.jobs.push(after(left, Event::LoansMissed(serial)));
    }

    /// Nothing is missing, or nobody waits. In an interruption that may be so only for now.
    pub(super) fn stop_waiting(&mut self) {
        self.pause_waiting();
        if !self.is_interrupted() || !self.holds_work() {
            self.loans.waited = Duration::ZERO;
        }
    }

    /// The chat's stream is interrupted.
    pub(super) fn pause_waiting(&mut self) {
        if let Some((_, since)) = self.loans.wait.take() {
            self.loans.waited += since.elapsed();
        }
    }

    pub(super) fn on_loans_late(&mut self, serial: u64) {
        let missing = self.loans.missing().filter(|_| self.waits(serial));
        if let Some(missing) = missing {
            self.notice(Severity::Info, format!("Waiting for {missing}"));
        }
    }

    pub(super) fn on_loans_missed(&mut self, serial: u64) {
        let missing = self.loans.missing().filter(|_| self.waits(serial));
        if let Some(missing) = missing {
            self.loans.give_up();
            let seconds = WAIT.as_secs();
            self.notice(
                Severity::Warning,
                format!("Refact goes on without {missing}: no answer within {seconds} seconds"),
            );
            self.send_held_prompts();
        }
    }

    fn waits(&self, serial: u64) -> bool {
        let wait = self.loans.wait;
        wait.is_some_and(|(wait, _)| wait == serial) && self.link == Link::Up
    }

    fn release(&self, lease: McpLease) {
        self.jobs
            .push(lease.release().map(|()| Event::Done).boxed());
    }

    pub(super) async fn release_loans(&mut self) {
        let loans = std::mem::take(&mut self.loans);
        let servers = loans.servers.into_iter();
        let servers = servers.filter_map(|loan| loan.state.into_lease());
        let leases = servers.chain(loans.skills.lease);
        let released = join_all(leases.map(McpLease::release));
        if tokio::time::timeout(CLOSE_TIMEOUT, released).await.is_err() {
            tracing::warn!("the chat's MCP servers were not released in time");
        }
    }
}
