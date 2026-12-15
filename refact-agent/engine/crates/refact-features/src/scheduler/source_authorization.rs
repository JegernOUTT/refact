//! Trusted human-approval bridge. This module never enrolls credential values.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use refact_apps_core::{SourceDefinition, SourceDriver};
use refact_scheduler_core::sources::{
    AutomationService, CredentialBinding, CredentialContext, EndpointGrant, SourceSnapshot,
};

use super::credentials::{AddedGrants, AutomationCredentialStore};
use crate::owned::Ticket;

pub(crate) const CHANGED: &str = "source configuration changed during credential approval";

/// What the caller's human approval is for: the approval goes on only while the source service
/// holds exactly that configuration, checked before any credential is written.
#[derive(Clone)]
pub(crate) enum Approved {
    /// A project collector: its driver, and the security digest of the approved definition, which
    /// its compiled policy carries (`owner_definition_digest`).
    Definition {
        driver: SourceDriver,
        digest: String,
    },
    /// An app's source: the published revision approved, which its app's sources must be
    /// configured with, that revision's definition of the source, and the digest of the source's
    /// compiled configuration the approval was made for (the definition with the policy the host
    /// applied to it). The policy changes independently of publication: a policy applied at the
    /// same revision changes only the digest.
    Published {
        revision: String,
        definition: SourceDefinition,
        digest: String,
    },
}

impl Approved {
    fn driver(&self) -> &SourceDriver {
        match self {
            Approved::Definition {
                driver, ..
            } => driver,
            Approved::Published {
                definition, ..
            } => &definition.driver,
        }
    }

    /// Whether `configured` is exactly the configuration approved.
    fn holds_for(&self, configured: &SourceSnapshot) -> bool {
        fn same(left: &impl serde::Serialize, right: &impl serde::Serialize) -> bool {
            serde_json::to_value(left).ok() == serde_json::to_value(right).ok()
        }
        match self {
            Approved::Definition {
                driver,
                digest,
            } => {
                same(&configured.definition.driver, driver)
                    && configured.policy.owner_definition_digest.as_deref() == Some(digest.as_str())
            }
            Approved::Published {
                revision,
                definition,
                digest,
            } => {
                configured.app_revision.as_deref() == Some(revision.as_str())
                    && same(&configured.definition, definition)
                    && configured.config_digest == *digest
            }
        }
    }
}

/// What an approval grants in the source service once the source's bindings are authorized: its
/// last step, made for exactly the configuration the bindings were authorized for.
pub(crate) enum FinalGrant {
    /// Nothing more: the caller's own approval (of the source's definition) covers the source, so
    /// the last step checks that the configuration is still the approved one.
    Bindings,
    /// The source's execution grant.
    Source,
    /// The source's endpoint grant.
    Endpoint(EndpointGrant),
}

/// Call only from an exact, actual-human approval port, under the caller's
/// canonical definition/published-revision guard. Listing, ticks, demand and
/// restart must never mint private-store authorizations.
///
/// The approval runs as a task of its own, one at a time per source: the credential store's open
/// and writes block (they run on the blocking pool), and a cancelled caller cannot leave bindings
/// authorized without the last step that keeps them. The approval reads the source's
/// configuration once (definition, policy, digest and its app's revision together) and goes on
/// only if that is exactly the `approved` one (a source replaced before, by another engine sharing
/// the source service or a configuration writer that does not take the approval's lock, gets
/// nothing); it authorizes the bindings for that digest, and makes `grant` for exactly that
/// digest; when that last step fails, for any reason (the source was removed or replaced
/// meanwhile), it revokes exactly the bindings it wrote, so bindings another approval wrote stay.
/// It is a step of the caller's admitted approval operation (`ticket`), which engine shutdown
/// drains before it shuts the source service down.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn authorize_source_bindings(
    root: &Path,
    sources: &Arc<AutomationService>,
    app: &str,
    source: &str,
    approved: Approved,
    grant: FinalGrant,
    ticket: &Ticket,
) -> Result<(), String> {
    let (root, sources, app, source) = (
        root.to_path_buf(),
        sources.clone(),
        app.to_string(),
        source.to_string(),
    );
    crate::owned::finish_detached_under("credential approval", ticket, |_| {
        approve(root, sources, app, source, approved, grant)
    })
    .await
}

/// The lock of one approved source (project root, app and source): its approvals run one after
/// another.
fn source_lock(root: &Path, app: &str, source: &str) -> Arc<tokio::sync::Mutex<()>> {
    type Locks = HashMap<(PathBuf, String, String), Weak<tokio::sync::Mutex<()>>>;
    static LOCKS: OnceLock<Mutex<Locks>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    let key = (root.to_path_buf(), app.to_string(), source.to_string());
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

/// A source's credential bindings, approved for its configuration `digest`.
#[derive(Clone)]
struct Approval {
    root: PathBuf,
    app: String,
    source: String,
    origin: String,
    digest: String,
    bindings: Vec<CredentialBinding>,
}

impl Approval {
    fn context(&self) -> CredentialContext<'_> {
        CredentialContext {
            app_id: &self.app,
            source_id: &self.source,
            config_digest: &self.digest,
            origin: &self.origin,
        }
    }

    /// Validates the entire requested set, then authorizes it in one write (blocking): the store
    /// and exactly the grants this approval added to it.
    fn authorize(&self) -> Result<(AutomationCredentialStore, AddedGrants), String> {
        #[cfg(test)]
        tests::reached(&self.root, tests::Point::Approving);
        let store = AutomationCredentialStore::open(&self.root, None)?;
        let metadata = store.list_metadata()?;
        // Validate the entire requested set before granting any member. The opaque
        // identity revision covers tenant, principal and scope as well as origin/header.
        for binding in &self.bindings {
            let revision = binding
                .expected_identity_revision
                .as_deref()
                .filter(|r| !r.is_empty())
                .ok_or("credential binding requires expected identity revision")?;
            if !metadata.iter().any(|m| {
                m.identity.id == binding.reference
                    && m.identity_revision == revision
                    && m.identity.origin == self.origin
                    && m.identity.header == binding.header.to_ascii_lowercase()
            }) {
                return Err("credential capability denied".into());
            }
        }
        let added = store.authorize_bindings(&self.context(), &self.bindings)?;
        #[cfg(test)]
        tests::reached(&self.root, tests::Point::Authorized);
        Ok((store, added))
    }
}

/// The origin of a network source's endpoint, which credential bindings are bound to.
fn network_origin(driver: &SourceDriver) -> Result<String, String> {
    let url = match driver {
        SourceDriver::HttpPoll {
            url, ..
        }
        | SourceDriver::Sse {
            url,
        }
        | SourceDriver::Websocket {
            url,
        } => url,
        _ => return Err("credential bindings require a network source".into()),
    };
    Ok(reqwest::Url::parse(url)
        .map_err(|_| "invalid collector endpoint")?
        .origin()
        .ascii_serialization())
}

async fn approve(
    root: PathBuf,
    sources: Arc<AutomationService>,
    app: String,
    source: String,
    expected: Approved,
    grant: FinalGrant,
) -> Result<(), String> {
    #[cfg(test)]
    tests::reached(&root, tests::Point::WaitingForSource);
    let _one_at_a_time = source_lock(&root, &app, &source).lock_owned().await;
    #[cfg(test)]
    tests::reached_step(&root, tests::Step::Snapshot).await;
    // The configuration this approval is for, read once, and nothing is written unless it is the
    // approved one.
    let approved = sources.source_snapshot(&app, &source).await?;
    if !expected.holds_for(&approved) {
        return Err(CHANGED.into());
    }
    let driver = expected.driver();
    approved.policy.validate()?;
    let written = if approved.policy.credential_bindings.is_empty() {
        None
    } else {
        let approval = Approval {
            root: root.clone(),
            app: app.clone(),
            source: source.clone(),
            origin: network_origin(driver)?,
            digest: approved.config_digest.clone(),
            bindings: approved.policy.credential_bindings,
        };
        Some(crate::owned::blocking(move || approval.authorize()).await?)
    };
    #[cfg(test)]
    tests::reached_step(&root, tests::Step::Grant).await;
    // The last step holds only for exactly the approved configuration.
    let granted = match grant {
        FinalGrant::Bindings => match sources.source_config_digest(&app, &source).await {
            Ok(current) if current == approved.config_digest => Ok(()),
            Ok(_) => Err(CHANGED.to_string()),
            Err(error) => Err(error),
        },
        FinalGrant::Source => {
            sources
                .set_grant_exact(&app, &source, &approved.config_digest, true)
                .await
        }
        FinalGrant::Endpoint(endpoint) => {
            sources
                .set_endpoint_grant_exact(&app, &source, &approved.config_digest, endpoint)
                .await
        }
    };
    let Err(error) = granted else {
        return Ok(());
    };
    // Whatever made the last step fail, the bindings it would have kept go again: exactly the
    // ones this approval wrote.
    if let Some((store, added)) = written {
        crate::owned::blocking(move || {
            #[cfg(test)]
            tests::reached(&root, tests::Point::Revoking);
            store.revoke_added(&added)
        })
        .await?;
    }
    Err(error)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use refact_apps_core::SourceDefinition;
    use refact_scheduler_core::sources::SourcePolicy;

    use super::super::credentials::CredentialIdentity;
    use super::*;

    /// A bound on every wait in these tests: a broken approval fails them instead of hanging.
    const WATCHDOG: Duration = Duration::from_secs(120);

    /// The points an approval passes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Point {
        /// About to wait for the source's previous approval (async: never held).
        WaitingForSource,
        /// About to open the credential store and authorize (blocking pool).
        Approving,
        /// The bindings are authorized (blocking pool).
        Authorized,
        /// The last step (the grant, or the configuration check) is next (async: held only by a
        /// [`HeldStep`] at [`Step::Grant`]).
        Granting,
        /// The last step failed: about to revoke the bindings this approval wrote (blocking pool).
        Revoking,
    }

    /// The async steps where a test can hold an approval ([`HeldStep`]).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Step {
        /// The approval holds its source's lock and reads the configuration next.
        Snapshot,
        /// The bindings are authorized; the last step (the grant, or the configuration check) is
        /// next. Announced as [`Point::Granting`].
        Grant,
        /// A project's exact approval wrote its definition approval; its credential step is next
        /// (`generic_runtime::apply_exact`).
        Credentials,
    }

    type Hook = Arc<dyn Fn(&Path, Point) + Send + Sync>;
    /// The arrival and the release of the first approval of a project held at a step.
    type StepHold = (
        PathBuf,
        Step,
        Arc<
            Mutex<
                Option<(
                    tokio::sync::oneshot::Sender<()>,
                    tokio::sync::oneshot::Receiver<()>,
                )>,
            >,
        >,
    );

    static HOOKS: Mutex<Vec<(u64, Hook)>> = Mutex::new(Vec::new());
    static STEP_HOLDS: Mutex<Vec<(u64, StepHold)>> = Mutex::new(Vec::new());

    /// An installed test hook, removed from its list when this drops.
    pub(crate) struct Installed<T: 'static> {
        id: u64,
        list: &'static Mutex<Vec<(u64, T)>>,
    }

    impl<T: 'static> Drop for Installed<T> {
        fn drop(&mut self) {
            self.list
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(id, _)| *id != self.id);
        }
    }

    fn install<T: 'static>(list: &'static Mutex<Vec<(u64, T)>>, hook: T) -> Installed<T> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        list.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, hook));
        Installed {
            id,
            list,
        }
    }

    fn installed<T: Clone>(list: &Mutex<Vec<(u64, T)>>) -> Vec<T> {
        list.lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, hook)| hook.clone())
            .collect()
    }

    pub(super) fn reached(root: &Path, point: Point) {
        for hook in installed(&HOOKS) {
            hook(root, point);
        }
    }

    /// An approval of the project `root` reached `step`: held there while a [`HeldStep`] of the
    /// project at that step holds it (the last step is also announced as [`Point::Granting`]).
    pub(crate) async fn reached_step(root: &Path, step: Step) {
        if step == Step::Grant {
            reached(root, Point::Granting);
        }
        let held = installed(&STEP_HOLDS)
            .into_iter()
            .filter(|(project, at, _)| project == root && *at == step)
            .find_map(|(_, _, hold)| hold.lock().unwrap().take());
        if let Some((arrived, release)) = held {
            let _ = arrived.send(());
            let _ = tokio::time::timeout(WATCHDOG, release).await;
        }
    }

    /// The approvals of one project as a test sees them: every point they reach is announced, and
    /// the first arrival at each held point (on the blocking pool) waits until the test releases
    /// it.
    pub(crate) struct Approvals {
        arrivals: tokio::sync::mpsc::UnboundedReceiver<Point>,
        release: std::sync::mpsc::Sender<()>,
        _hook: Installed<Hook>,
    }

    impl Approvals {
        pub(crate) fn watch(root: &Path, held: &'static [Point]) -> Self {
            assert!(
                !held.contains(&Point::WaitingForSource) && !held.contains(&Point::Granting),
                "async points are not held here (the last step is held with HeldGrant)"
            );
            let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let released = Mutex::new(released);
            let holding = Mutex::new(held.to_vec());
            let root = root.to_path_buf();
            let hook: Hook = Arc::new(move |at: &Path, point: Point| {
                if at != root {
                    return;
                }
                let _ = arrived.send(point);
                let hold = {
                    let mut holding = holding.lock().unwrap();
                    let position = holding.iter().position(|held| *held == point);
                    position.map(|position| holding.remove(position)).is_some()
                };
                if hold {
                    let _ = released.lock().unwrap().recv_timeout(WATCHDOG);
                }
            });
            Self {
                arrivals,
                release,
                _hook: install(&HOOKS, hook),
            }
        }

        /// The next point an approval reached, which must be `expected`.
        pub(crate) async fn next(&mut self, expected: Point) {
            let point = tokio::time::timeout(WATCHDOG, self.arrivals.recv())
                .await
                .unwrap_or_else(|_| panic!("watchdog: no approval reached {expected:?}"))
                .expect("the approval hook is installed");
            assert_eq!(point, expected);
        }

        /// Lets the approval held at a point go on.
        pub(crate) fn release(&self) {
            self.release.send(()).unwrap();
        }
    }

    /// The first approval of a project that reaches a step, held there until the test releases it.
    pub(crate) struct HeldStep {
        step: Step,
        arrived: Option<tokio::sync::oneshot::Receiver<()>>,
        release: Option<tokio::sync::oneshot::Sender<()>>,
        _hook: Installed<StepHold>,
    }

    impl HeldStep {
        pub(crate) fn at(root: &Path, step: Step) -> Self {
            let (entered, arrived) = tokio::sync::oneshot::channel();
            let (release, released) = tokio::sync::oneshot::channel();
            let hold = Arc::new(Mutex::new(Some((entered, released))));
            Self {
                step,
                arrived: Some(arrived),
                release: Some(release),
                _hook: install(&STEP_HOLDS, (root.to_path_buf(), step, hold)),
            }
        }

        /// Waits until the approval is held at the step.
        pub(crate) async fn held(&mut self) {
            let step = self.step;
            tokio::time::timeout(WATCHDOG, self.arrived.take().unwrap())
                .await
                .unwrap_or_else(|_| panic!("watchdog: no approval reached {step:?}"))
                .unwrap();
        }

        pub(crate) fn release(&mut self) {
            let _ = self.release.take().unwrap().send(());
        }
    }

    /// `task`'s outcome, within the watchdog.
    pub(crate) async fn joined<T>(
        task: tokio::task::JoinHandle<T>,
    ) -> Result<T, tokio::task::JoinError> {
        tokio::time::timeout(WATCHDOG, task)
            .await
            .expect("watchdog: the task never finished")
    }

    /// Waits, within the watchdog, until `done` holds.
    pub(crate) async fn eventually(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(WATCHDOG, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("watchdog: {what}"));
    }

    const ORIGIN: &str = "https://example.com";

    /// A project with one network source of app `app` whose policy binds an enrolled credential.
    struct Fixture {
        _project: tempfile::TempDir,
        root: std::path::PathBuf,
        sources: Arc<AutomationService>,
        store: AutomationCredentialStore,
        binding: CredentialBinding,
        policy: SourcePolicy,
        /// The source as revision `r1` of the app defines it: what the approvals approve.
        definition: SourceDefinition,
        approvals: Arc<crate::owned::Operations>,
    }

    impl Fixture {
        async fn new() -> Self {
            let project = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(project.path()).unwrap();
            let sources = AutomationService::new_suspended(&root).unwrap();
            let definition = SourceDefinition {
                source_id: "secure".into(),
                channel: "values".into(),
                driver: SourceDriver::Sse {
                    url: format!("{ORIGIN}/events"),
                },
                permissions: vec![],
            };
            sources
                .configure("app", "r1".into(), vec![definition.clone()])
                .await
                .unwrap();
            let store = AutomationCredentialStore::open(&root, None).unwrap();
            let metadata = store
                .set(
                    CredentialIdentity {
                        id: "fixture-token".into(),
                        origin: ORIGIN.into(),
                        header: "authorization".into(),
                        tenant: "fixture-tenant".into(),
                        principal: "fixture-reader".into(),
                        scope: vec!["read".into()],
                    },
                    "fixture-secret".into(),
                    None,
                )
                .unwrap();
            let binding = CredentialBinding {
                reference: metadata.identity.id.clone(),
                header: metadata.identity.header.clone(),
                scheme: Some("Bearer".into()),
                expected_identity_revision: Some(metadata.identity_revision.clone()),
            };
            let policy = SourcePolicy {
                credential_bindings: vec![binding.clone()],
                ..Default::default()
            };
            sources
                .set_policy("app", "secure", policy.clone())
                .await
                .unwrap();
            Self {
                _project: project,
                root,
                sources,
                store,
                binding,
                policy,
                definition,
                approvals: Default::default(),
            }
        }

        async fn digest(&self) -> String {
            self.sources
                .source_config_digest("app", "secure")
                .await
                .unwrap()
        }

        /// Whether the binding is authorized for the configuration `digest`.
        fn authorized_for(&self, digest: &str) -> bool {
            self.store.is_authorized(
                &CredentialContext {
                    app_id: "app",
                    source_id: "secure",
                    config_digest: digest,
                    origin: ORIGIN,
                },
                &self.binding,
            )
        }

        /// Whether the source is granted, and its endpoint grant.
        async fn grants(&self) -> Option<(bool, Option<EndpointGrant>)> {
            self.sources.grants_for_test("app", "secure").await
        }

        /// A changed configuration of the source.
        async fn change(&self) {
            self.sources
                .set_policy(
                    "app",
                    "secure",
                    SourcePolicy {
                        timeout_ms: self.policy.timeout_ms + 5_000,
                        ..self.policy.clone()
                    },
                )
                .await
                .unwrap();
        }

        /// The approved configuration again.
        async fn restore(&self) {
            self.sources
                .set_policy("app", "secure", self.policy.clone())
                .await
                .unwrap();
        }

        /// Another configuration of the source at the same origin (another path), with the same
        /// credential bindings.
        async fn replace_at_the_same_origin(&self) {
            self.sources
                .configure(
                    "app",
                    "r2".into(),
                    vec![SourceDefinition {
                        source_id: "secure".into(),
                        channel: "values".into(),
                        driver: SourceDriver::Sse {
                            url: format!("{ORIGIN}/other-events"),
                        },
                        permissions: vec![],
                    }],
                )
                .await
                .unwrap();
            self.sources
                .set_policy("app", "secure", self.policy.clone())
                .await
                .unwrap();
        }

        /// Another revision of the app, published and configured by another engine sharing the
        /// source service: the source keeps its driver but changes otherwise (its channel), with
        /// the same credential bindings.
        async fn republish_with_the_same_driver(&self) {
            self.sources
                .configure(
                    "app",
                    "r2".into(),
                    vec![SourceDefinition {
                        channel: "other-values".into(),
                        ..self.definition.clone()
                    }],
                )
                .await
                .unwrap();
            self.sources
                .set_policy("app", "secure", self.policy.clone())
                .await
                .unwrap();
        }

        /// How many hold or wait for the source's approval lock.
        fn in_line(&self) -> usize {
            Arc::strong_count(&source_lock(&self.root, "app", "secure")) - 1
        }

        /// An approval of revision `r1`'s source as configured when the approval is asked for, as
        /// an admitted approval operation of its own.
        async fn approval(&self, grant: FinalGrant) -> tokio::task::JoinHandle<Result<(), String>> {
            let (root, sources, approvals) = (
                self.root.clone(),
                self.sources.clone(),
                self.approvals.clone(),
            );
            let approved = Approved::Published {
                revision: "r1".into(),
                definition: self.definition.clone(),
                digest: self.digest().await,
            };
            tokio::spawn(async move {
                crate::owned::finish_detached("test approval", &approvals, |ticket| async move {
                    authorize_source_bindings(
                        &root, &sources, "app", "secure", approved, grant, &ticket,
                    )
                    .await
                })
                .await
            })
        }
    }

    fn endpoint(origin: &str) -> FinalGrant {
        FinalGrant::Endpoint(EndpointGrant {
            origin: origin.into(),
            allowed_private_ips: vec![],
        })
    }

    /// An approval whose caller is cancelled still checks the configuration it authorized the
    /// bindings for: when that changed meanwhile, the bindings are revoked.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_approval_still_revokes_bindings_of_a_changed_configuration() {
        let fixture = Fixture::new().await;
        let approved = fixture.digest().await;
        let mut approvals = Approvals::watch(&fixture.root, &[Point::Authorized]);
        let caller = fixture.approval(FinalGrant::Bindings).await;
        approvals.next(Point::WaitingForSource).await;
        approvals.next(Point::Approving).await;
        approvals.next(Point::Authorized).await;
        assert!(
            fixture.authorized_for(&approved),
            "the binding was not authorized"
        );
        caller.abort();
        assert!(matches!(joined(caller).await, Err(error) if error.is_cancelled()));
        fixture.change().await;
        approvals.release();
        approvals.next(Point::Granting).await;
        approvals.next(Point::Revoking).await;
        eventually(
            "the binding authorized for the old configuration stayed",
            || !fixture.authorized_for(&approved),
        )
        .await;
    }

    /// A source removed while its bindings are being approved loses them: the approval revokes
    /// what it authorized and reports the removal.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_removed_during_an_approval_loses_its_bindings() {
        let fixture = Fixture::new().await;
        let approved = fixture.digest().await;
        let mut approvals = Approvals::watch(&fixture.root, &[Point::Authorized]);
        let caller = fixture.approval(FinalGrant::Bindings).await;
        approvals.next(Point::WaitingForSource).await;
        approvals.next(Point::Approving).await;
        approvals.next(Point::Authorized).await;
        assert!(
            fixture.authorized_for(&approved),
            "the binding was not authorized"
        );
        fixture.sources.unconfigure("app").await.unwrap();
        approvals.release();
        assert_eq!(
            joined(caller).await.unwrap(),
            Err("source not configured".to_string())
        );
        assert!(
            !fixture.authorized_for(&approved),
            "the removed source kept the binding"
        );
    }

    /// An approval that saw the configuration change and is about to revoke cannot take a newer
    /// approval of the same (restored) configuration with it: approvals of a source run one after
    /// another, so the newer one waits in line and authorizes after the older one revoked.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_older_approval_cannot_revoke_a_newer_one() {
        let fixture = Fixture::new().await;
        let approved = fixture.digest().await;
        let mut approvals = Approvals::watch(&fixture.root, &[Point::Authorized, Point::Revoking]);
        let older = fixture.approval(FinalGrant::Bindings).await;
        approvals.next(Point::WaitingForSource).await;
        approvals.next(Point::Approving).await;
        approvals.next(Point::Authorized).await;
        fixture.change().await;
        approvals.release();
        approvals.next(Point::Granting).await;
        approvals.next(Point::Revoking).await;
        older.abort();
        assert!(matches!(joined(older).await, Err(error) if error.is_cancelled()));
        // The approved configuration is back, and a newer approval of it is made.
        fixture.restore().await;
        assert_eq!(fixture.digest().await, approved);
        let newer = fixture.approval(FinalGrant::Bindings).await;
        approvals.next(Point::WaitingForSource).await;
        // The older approval, held before its revocation, still holds the source's lock: the
        // newer one waits in line for it.
        eventually("the newer approval never waited for the older one", || {
            fixture.in_line() == 2
        })
        .await;
        approvals.release();
        assert_eq!(joined(newer).await.unwrap(), Ok(()));
        assert!(
            fixture.authorized_for(&approved),
            "the older approval's revocation removed the newer approval's binding"
        );
    }

    /// A source removed between an approval's last check and its grant (by another engine sharing
    /// the source service, or a configuration writer that does not take the approval's lock) is
    /// not granted, and the approval revokes the bindings it wrote.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_removed_before_its_grant_keeps_no_binding() {
        let fixture = Fixture::new().await;
        let approved = fixture.digest().await;
        let mut granting = HeldStep::at(&fixture.root, Step::Grant);
        let caller = fixture.approval(FinalGrant::Source).await;
        granting.held().await;
        assert!(
            fixture.authorized_for(&approved),
            "the binding was not authorized"
        );
        fixture.sources.unconfigure("app").await.unwrap();
        granting.release();
        assert_eq!(
            joined(caller).await.unwrap(),
            Err("source not configured".to_string())
        );
        assert!(
            !fixture.authorized_for(&approved),
            "the removed source kept the binding its approval wrote"
        );
    }

    /// A source replaced at the same origin between an approval's last check and its endpoint
    /// grant gets no endpoint grant: the grant holds for the approved configuration only, not for
    /// whatever has its origin. The approval revokes the bindings it wrote.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_replaced_at_the_same_origin_before_its_endpoint_grant_gets_nothing() {
        let fixture = Fixture::new().await;
        let approved = fixture.digest().await;
        let mut granting = HeldStep::at(&fixture.root, Step::Grant);
        let caller = fixture.approval(endpoint(ORIGIN)).await;
        granting.held().await;
        assert!(
            fixture.authorized_for(&approved),
            "the binding was not authorized"
        );
        fixture.replace_at_the_same_origin().await;
        let replacement = fixture.digest().await;
        assert_ne!(replacement, approved);
        granting.release();
        assert_eq!(
            joined(caller).await.unwrap(),
            Err("source config digest changed".to_string())
        );
        let (granted, endpoint) = fixture
            .grants()
            .await
            .expect("the replacement is configured");
        assert!(
            endpoint.is_none() && !granted,
            "the replacement got the grant approved for the configuration it replaced"
        );
        assert!(
            !fixture.authorized_for(&approved),
            "the replaced configuration kept the binding its approval wrote"
        );
        assert!(!fixture.authorized_for(&replacement));
    }

    /// Another engine sharing the source service publishes and configures another revision of the
    /// app before the approval reads the configuration; the source keeps its driver. The approval
    /// is for revision `r1`'s source, so it writes no binding and grants nothing (the tests above
    /// hold after the configuration was read; this one holds before).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_source_republished_with_the_same_driver_before_its_snapshot_gets_nothing() {
        let fixture = Fixture::new().await;
        let approved = fixture.digest().await;
        let mut snapshot = HeldStep::at(&fixture.root, Step::Snapshot);
        let caller = fixture.approval(FinalGrant::Source).await;
        snapshot.held().await;
        fixture.republish_with_the_same_driver().await;
        let republished = fixture.digest().await;
        assert_ne!(republished, approved);
        snapshot.release();
        assert_eq!(joined(caller).await.unwrap(), Err(CHANGED.to_string()));
        assert!(!fixture.authorized_for(&approved));
        assert!(
            !fixture.authorized_for(&republished),
            "the republished source got the binding approved for r1"
        );
        let (granted, _) = fixture.grants().await.expect("the source is configured");
        assert!(
            !granted,
            "the republished source was granted on r1's approval"
        );
    }

    /// An approval whose last step fails revokes only the bindings it wrote itself: the binding an
    /// earlier approval of the same configuration wrote stays, with the source it granted.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_last_step_revokes_only_what_its_approval_wrote() {
        let fixture = Fixture::new().await;
        let approved = fixture.digest().await;
        assert_eq!(
            joined(fixture.approval(FinalGrant::Source).await)
                .await
                .unwrap(),
            Ok(())
        );
        assert!(
            fixture.authorized_for(&approved),
            "the binding was not authorized"
        );
        // A later approval finds that binding written; its endpoint grant (another origin) fails.
        let refused = fixture.approval(endpoint("https://other.example")).await;
        assert_eq!(
            joined(refused).await.unwrap(),
            Err("endpoint grant mismatch".to_string())
        );
        assert!(
            fixture.authorized_for(&approved),
            "the refused approval revoked the binding an earlier approval wrote"
        );
        assert_eq!(
            fixture.grants().await.map(|(granted, _)| granted),
            Some(true)
        );
    }
}
