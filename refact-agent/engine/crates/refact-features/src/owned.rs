//! Work that must finish once it starts, whatever becomes of the callers waiting for it, and
//! blocking calls kept off the async workers.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt, Shared};

/// How owned work ended. A panic travels as its message: the shared outcome itself never panics
/// (a panic inside `futures::future::Shared` poisons it without waking the waiters that found it
/// being polled, so they would wait forever), and each caller resumes it on its own.
#[derive(Clone, Debug)]
pub(crate) enum Ended<T> {
    Done(Result<T, String>),
    Panicked(String),
}

impl<T> Ended<T> {
    /// This caller's outcome: the work's result, or its panic resumed here.
    pub(crate) fn into_result(self) -> Result<T, String> {
        match self {
            Ended::Done(result) => result,
            Ended::Panicked(message) => std::panic::resume_unwind(Box::new(message)),
        }
    }
}

/// Runs `work` to its end, a panic caught as its message.
async fn settle<T>(work: impl Future<Output = Result<T, String>>) -> Ended<T> {
    match AssertUnwindSafe(work).catch_unwind().await {
        Ok(result) => Ended::Done(result),
        Err(panic) => Ended::Panicked(panic_message(panic.as_ref())),
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            panic
                .downcast_ref::<&str>()
                .map(|message| message.to_string())
        })
        .unwrap_or_else(|| "owned work panicked".to_string())
}

/// How owned work ended, shared by every caller waiting for it; a caller takes its outcome with
/// [`wait`].
pub(crate) type SharedOutcome<T> = Shared<BoxFuture<'static, Ended<T>>>;

/// Owned work's place before it is spawned: [`unspawned`] makes it with the work's shared outcome,
/// [`Unspawned::spawn`] runs the work.
pub(crate) struct Unspawned<T> {
    deliver: tokio::sync::oneshot::Sender<Ended<T>>,
}

/// The shared outcome of owned work spawned later with [`Unspawned::spawn`]: a registry can
/// publish the outcome under its lock and spawn the work once the lock is released (spawning
/// drops the work at once when the runtime is shutting down, and the work's guards may take that
/// lock). Work dropped before it ends, spawned or not, ends the outcome as cancelled.
pub(crate) fn unspawned<T>() -> (Unspawned<T>, SharedOutcome<T>)
where
    T: Clone + Send + Sync + 'static,
{
    let (deliver, delivered) = tokio::sync::oneshot::channel();
    let outcome = async move {
        let ended = match delivered.await {
            Ok(ended) => ended,
            // Panics are caught in the task: it ended this way only when it never ran to its end
            // (its runtime shut down, or it was never spawned).
            Err(_) => Ended::Done(Err("owned work was cancelled".to_string())),
        };
        #[cfg(test)]
        if let Ended::Panicked(message) = &ended {
            test_hooks::settling_panic(message);
        }
        ended
    }
    .boxed()
    .shared();
    (
        Unspawned {
            deliver,
        },
        outcome,
    )
}

impl<T: Send + 'static> Unspawned<T> {
    /// Runs `work` as a task of its own; how it ends settles the shared outcome.
    pub(crate) fn spawn(self, work: impl Future<Output = Result<T, String>> + Send + 'static) {
        let deliver = self.deliver;
        tokio::spawn(async move {
            let _ = deliver.send(settle(work).await);
        });
    }
}

/// Runs `work` as a task of its own and shares how it ended with every caller: a caller that is
/// cancelled stops waiting, the work goes on.
pub(crate) fn spawn_shared<T>(
    work: impl Future<Output = Result<T, String>> + Send + 'static,
) -> SharedOutcome<T>
where
    T: Clone + Send + Sync + 'static,
{
    let (place, outcome) = unspawned();
    place.spawn(work);
    outcome
}

/// This caller's outcome of shared owned work: its result, or its panic resumed here.
pub(crate) async fn wait<T: Clone>(outcome: SharedOutcome<T>) -> Result<T, String> {
    outcome.await.into_result()
}

/// The operations of one service that must finish once admitted (a project's approvals, say):
/// admitted until the service closes their admission; draining waits until every admitted one
/// ended, whatever became of its caller.
pub(crate) struct Operations {
    /// What these operations belong to, for the drain's progress reports.
    label: String,
    state: tokio::sync::watch::Sender<OperationsState>,
}

#[derive(Default)]
struct OperationsState {
    closed: bool,
    next: u64,
    /// The admitted operations that have not ended, by admission, with their names.
    running: std::collections::BTreeMap<u64, &'static str>,
}

impl Default for Operations {
    fn default() -> Self {
        Self::new(String::new())
    }
}

/// How often a drain that still waits reports what it waits for.
const DRAIN_REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// One admitted operation, shared by its nested steps: it runs until its last ticket drops (its
/// task and every nested task ended, or were dropped with their runtime).
#[derive(Clone)]
pub(crate) struct Ticket {
    _admission: Arc<Admission>,
}

struct Admission {
    operations: Arc<Operations>,
    id: u64,
}

impl Drop for Admission {
    fn drop(&mut self) {
        let id = self.id;
        self.operations.state.send_modify(|state| {
            state.running.remove(&id);
        });
    }
}

impl Operations {
    /// The operations of `label` (what the drain's progress reports name).
    pub(crate) fn new(label: String) -> Self {
        Self {
            label,
            state: tokio::sync::watch::Sender::new(OperationsState::default()),
        }
    }

    /// Admits one operation named `what`, unless admission is closed.
    pub(crate) fn admit(self: &Arc<Self>, what: &'static str) -> Option<Ticket> {
        let mut admitted = None;
        self.state.send_if_modified(|state| {
            if state.closed {
                return false;
            }
            let id = state.next;
            state.next += 1;
            state.running.insert(id, what);
            admitted = Some(id);
            true
        });
        admitted.map(|id| Ticket {
            _admission: Arc::new(Admission {
                operations: self.clone(),
                id,
            }),
        })
    }

    /// How many drains wait for admitted operations to end (tests only).
    #[cfg(test)]
    pub(crate) fn closings_waiting(&self) -> usize {
        self.state.receiver_count()
    }

    /// Refuses new operations from now on.
    pub(crate) fn close_admission(&self) {
        self.state.send_modify(|state| state.closed = true);
    }

    /// Waits until every admitted operation ended. It never gives up on operations still running
    /// (their compensation must not be torn down), but every [`DRAIN_REPORT_EVERY`] it reports
    /// what it still waits for.
    pub(crate) async fn drained(&self) {
        let mut state = self.state.subscribe();
        loop {
            let ended = tokio::time::timeout(
                DRAIN_REPORT_EVERY,
                state.wait_for(|state| state.running.is_empty()),
            )
            .await
            .is_ok();
            if ended {
                return;
            }
            let running: Vec<&'static str> =
                self.state.borrow().running.values().copied().collect();
            report_slow_drain(&self.label, &running);
        }
    }

    /// Refuses new operations, then waits until every admitted one ended.
    pub(crate) async fn close(&self) {
        self.close_admission();
        self.drained().await;
    }
}

/// Logs what a drain still waits for.
fn report_slow_drain(label: &str, running: &[&'static str]) {
    #[cfg(test)]
    test_hooks::slow_drain(label, running);
    tracing::warn!(
        "{label}: shutdown still waits for {} admitted operation(s): {}",
        running.len(),
        running.join(", ")
    );
}

/// Runs `work` as a task of its own, admitted among `operations` (refused once their admission is
/// closed, and draining them waits for it), that finishes even when its caller stops waiting
/// (`what` names it): the caller gets the result, or the panic resumed; an outcome nobody takes any
/// more (the caller went away before it was delivered, or before taking it) is logged instead of
/// dropped. `work` gets the operation's ticket, for nested steps ([`finish_detached_under`]).
pub(crate) async fn finish_detached<T, F>(
    what: &'static str,
    operations: &Arc<Operations>,
    work: impl FnOnce(Ticket) -> F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let ticket = operations
        .admit(what)
        .ok_or_else(|| format!("{what} refused: shutting down"))?;
    run_detached(what, ticket, work).await
}

/// [`finish_detached`] for a nested step of an operation already admitted: it runs under that
/// operation's `ticket`, so closing admission between the two cannot refuse it, and a drain waits
/// for it as part of the operation.
pub(crate) async fn finish_detached_under<T, F>(
    what: &'static str,
    ticket: &Ticket,
    work: impl FnOnce(Ticket) -> F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    run_detached(what, ticket.clone(), work).await
}

async fn run_detached<T, F>(
    what: &'static str,
    ticket: Ticket,
    work: impl FnOnce(Ticket) -> F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let (deliver, delivered) = tokio::sync::oneshot::channel();
    let work = work(ticket.clone());
    tokio::spawn(async move {
        // Admitted until the work ended and its outcome is delivered or reported.
        let _ticket = ticket;
        if let Err(undelivered) = deliver.send(settle(work).await) {
            report_undelivered(what, undelivered);
        }
        #[cfg(test)]
        test_hooks::delivery_sent(what);
    });
    Delivery {
        what,
        delivered: Some(delivered),
    }
    .received()
    .await
}

/// The caller's end of detached work. An outcome delivered but never taken (the caller went away
/// right after the delivery) is reported when this drops.
struct Delivery<T> {
    what: &'static str,
    delivered: Option<tokio::sync::oneshot::Receiver<Ended<T>>>,
}

impl<T> Delivery<T> {
    async fn received(mut self) -> Result<T, String> {
        let delivered = self
            .delivered
            .as_mut()
            .expect("a delivery is received once");
        let ended = delivered.await;
        self.delivered = None;
        match ended {
            Ok(ended) => ended.into_result(),
            Err(_) => Err(format!("{} was cancelled", self.what)),
        }
    }
}

impl<T> Drop for Delivery<T> {
    fn drop(&mut self) {
        if let Some(mut delivered) = self.delivered.take() {
            // Closed first: either the outcome is already in and taken here, or the work's send
            // fails and the work reports the outcome itself. Nothing falls between the two.
            delivered.close();
            let taken = delivered.try_recv();
            // Nothing in yet, and this end is still there: a send from now on fails.
            #[cfg(test)]
            if taken.is_err() {
                test_hooks::delivery_found_nothing(self.what);
            }
            if let Ok(ended) = taken {
                report_undelivered(self.what, ended);
            }
        }
    }
}

/// Logs how detached work ended when nobody takes its outcome any more.
fn report_undelivered<T>(what: &'static str, ended: Ended<T>) {
    #[cfg(test)]
    test_hooks::undelivered(what, &ended);
    match ended {
        Ended::Done(Err(error)) => {
            tracing::warn!("{what} failed after its caller stopped waiting: {error}")
        }
        Ended::Panicked(message) => {
            tracing::warn!("{what} panicked after its caller stopped waiting: {message}")
        }
        Ended::Done(Ok(_)) => {}
    }
}

/// Runs a blocking call (SQLite and its fsync, the credential store) on the blocking pool, so it
/// never stalls an async worker. A panic in it stays a panic.
pub(crate) async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    match tokio::task::spawn_blocking(call).await {
        Ok(result) => result,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => Err(format!("blocking call was cancelled: {error}")),
        },
    }
}

/// A point inside the shared outcome's poll, for tests that drive other waiters there.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::sync::Mutex;

    type Hook = (String, Box<dyn FnOnce() + Send>);

    static SETTLING_PANIC: Mutex<Option<Hook>> = Mutex::new(None);

    /// Runs `hook` once, inside the poll that settles a shared outcome as a panic whose message
    /// contains `token`, before the outcome is settled.
    pub(crate) fn on_settling_panic(token: &str, hook: impl FnOnce() + Send + 'static) {
        *SETTLING_PANIC.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((token.to_string(), Box::new(hook)));
    }

    pub(super) fn settling_panic(message: &str) {
        let hook = {
            let mut slot = SETTLING_PANIC.lock().unwrap_or_else(|e| e.into_inner());
            match slot.take() {
                Some((token, hook)) if message.contains(&token) => Some(hook),
                other => {
                    *slot = other;
                    None
                }
            }
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    static UNDELIVERED: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

    pub(super) fn undelivered<T>(what: &'static str, ended: &super::Ended<T>) {
        let outcome = match ended {
            super::Ended::Done(Ok(_)) => "done".to_string(),
            super::Ended::Done(Err(error)) => format!("failed: {error}"),
            super::Ended::Panicked(message) => format!("panicked: {message}"),
        };
        UNDELIVERED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((what, outcome));
    }

    /// The outcomes of detached work named `what` that were reported because nobody took them.
    pub(crate) fn undelivered_reports(what: &str) -> Vec<String> {
        UNDELIVERED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(reported, _)| *reported == what)
            .map(|(_, outcome)| outcome.clone())
            .collect()
    }

    type DeliveryHook = (&'static str, Box<dyn FnOnce() + Send>);

    static DELIVERY_FOUND_NOTHING: Mutex<Vec<DeliveryHook>> = Mutex::new(Vec::new());
    static DELIVERY_SENT: Mutex<Vec<DeliveryHook>> = Mutex::new(Vec::new());

    fn take(hooks: &Mutex<Vec<DeliveryHook>>, what: &str) -> Option<Box<dyn FnOnce() + Send>> {
        let mut hooks = hooks.lock().unwrap_or_else(|e| e.into_inner());
        let position = hooks.iter().position(|(named, _)| *named == what)?;
        Some(hooks.remove(position).1)
    }

    /// Runs `hook` once when the caller's end of the detached work named `what` is dropped, closed
    /// and found nothing delivered, while that end is still there.
    pub(crate) fn on_delivery_found_nothing(
        what: &'static str,
        hook: impl FnOnce() + Send + 'static,
    ) {
        DELIVERY_FOUND_NOTHING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((what, Box::new(hook)));
    }

    /// Runs `hook` once after the detached work named `what` tried to deliver its outcome.
    pub(crate) fn on_delivery_sent(what: &'static str, hook: impl FnOnce() + Send + 'static) {
        DELIVERY_SENT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((what, Box::new(hook)));
    }

    pub(super) fn delivery_found_nothing(what: &'static str) {
        if let Some(hook) = take(&DELIVERY_FOUND_NOTHING, what) {
            hook();
        }
    }

    pub(super) fn delivery_sent(what: &'static str) {
        if let Some(hook) = take(&DELIVERY_SENT, what) {
            hook();
        }
    }

    static SLOW_DRAINS: Mutex<Vec<(String, Vec<&'static str>)>> = Mutex::new(Vec::new());

    pub(super) fn slow_drain(label: &str, running: &[&'static str]) {
        SLOW_DRAINS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((label.to_string(), running.to_vec()));
    }

    /// What the drains of `label` reported they still waited for, report by report.
    pub(crate) fn slow_drain_reports(label: &str) -> Vec<Vec<&'static str>> {
        SLOW_DRAINS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(reported, _)| reported == label)
            .map(|(_, running)| running.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A bound on every wait in these tests.
    const WATCHDOG: Duration = Duration::from_secs(120);

    /// Detached work reports a failure nobody takes: whether its caller went away before the
    /// failure was delivered, or right after the delivery and before taking it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failure_nobody_takes_is_reported() {
        const BEFORE: &str = "owned probe: caller gone before the delivery";
        const AFTER: &str = "owned probe: caller gone after the delivery";
        let operations = Arc::new(Operations::default());
        let failing = |what: &'static str| async move { Err::<(), _>(format!("{what} failed")) };
        let mut before = Box::pin(finish_detached(BEFORE, &operations, |_| failing(BEFORE)));
        let mut after = Box::pin(finish_detached(AFTER, &operations, |_| failing(AFTER)));
        // Both callers spawn their work, which this runtime runs only once this task yields.
        assert!(futures::poll!(before.as_mut()).is_pending());
        assert!(futures::poll!(after.as_mut()).is_pending());
        drop(before);
        // The work runs to its end and delivers: the first outcome to nobody, the second to a
        // caller that then goes away without taking it.
        tokio::task::yield_now().await;
        drop(after);
        assert_eq!(
            test_hooks::undelivered_reports(BEFORE),
            vec![format!("failed: {BEFORE} failed")]
        );
        assert_eq!(
            test_hooks::undelivered_reports(AFTER),
            vec![format!("failed: {AFTER} failed")],
            "an outcome delivered to a caller that went away before taking it was dropped"
        );
    }

    /// Closing operations refuses new ones and waits until every admitted one ended, including one
    /// whose caller went away.
    #[tokio::test(flavor = "current_thread")]
    async fn closing_waits_for_admitted_operations_and_refuses_new_ones() {
        let operations = Arc::new(Operations::default());
        let (started, running) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (ended, mut end) = tokio::sync::oneshot::channel::<()>();
        let caller = tokio::spawn({
            let operations = operations.clone();
            async move {
                finish_detached("owned probe: admitted", &operations, |_| async move {
                    let _ = started.send(());
                    let _ = released.await;
                    let _ = ended.send(());
                    Ok(())
                })
                .await
            }
        });
        tokio::time::timeout(WATCHDOG, running)
            .await
            .expect("watchdog: the admitted operation never started")
            .unwrap();
        caller.abort();
        let _ = caller.await;
        let mut closing = Box::pin(operations.close());
        assert!(
            futures::poll!(closing.as_mut()).is_pending(),
            "closing returned while an admitted operation still ran"
        );
        assert_eq!(
            finish_detached("owned probe: late", &operations, |_| async { Ok(()) }).await,
            Err("owned probe: late refused: shutting down".to_string())
        );
        let _ = release.send(());
        tokio::time::timeout(WATCHDOG, closing)
            .await
            .expect("watchdog: closing never returned");
        assert!(
            end.try_recv().is_ok(),
            "closing returned before the admitted operation ended"
        );
    }

    /// A caller that goes away while its work delivers: the caller's end closes before it looks
    /// for the outcome, so the work's send either lands first (and the caller's end reports it) or
    /// fails (and the work reports it). Here the work sends after that end found nothing and
    /// before it is gone: a send an unclosed end accepted there would reach nobody.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failure_delivered_while_its_caller_goes_away_is_reported() {
        const WHAT: &str = "owned probe: caller gone during the delivery";
        let operations = Arc::new(Operations::default());
        let (open, gate) = tokio::sync::oneshot::channel::<()>();
        let (sent, sending) = std::sync::mpsc::channel::<()>();
        test_hooks::on_delivery_sent(WHAT, move || {
            let _ = sent.send(());
        });
        // Dropping the caller's end lets the work finish and deliver once that end found nothing,
        // and waits until the work tried.
        test_hooks::on_delivery_found_nothing(WHAT, move || {
            let _ = open.send(());
            sending
                .recv_timeout(WATCHDOG)
                .expect("watchdog: the work never tried to deliver");
        });
        let mut caller = Box::pin(finish_detached(WHAT, &operations, |_| async move {
            let _ = gate.await;
            Err::<(), _>(format!("{WHAT} failed"))
        }));
        assert!(futures::poll!(caller.as_mut()).is_pending());
        drop(caller);
        assert_eq!(
            test_hooks::undelivered_reports(WHAT),
            vec![format!("failed: {WHAT} failed")],
            "an outcome delivered while its caller went away was dropped"
        );
    }

    /// A nested step runs under its operation's ticket: closing admission after the operation was
    /// admitted does not refuse the step, and draining waits for the step too.
    #[tokio::test(flavor = "current_thread")]
    async fn a_nested_step_runs_under_its_operation_after_admission_closed() {
        let operations = Arc::new(Operations::default());
        let (step, stepping) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let outer = tokio::spawn({
            let operations = operations.clone();
            async move {
                finish_detached("owned probe: outer", &operations, |ticket| async move {
                    // Admission closes here, between the operation and its nested step.
                    let _ = stepping.await;
                    finish_detached_under("owned probe: nested", &ticket, |_| async move {
                        let _ = released.await;
                        Ok("nested done")
                    })
                    .await
                })
                .await
            }
        });
        tokio::task::yield_now().await;
        operations.close_admission();
        let mut drained = Box::pin(operations.drained());
        assert!(futures::poll!(drained.as_mut()).is_pending());
        let _ = step.send(());
        let _ = release.send(());
        assert_eq!(joined(outer).await.unwrap(), Ok("nested done"));
        tokio::time::timeout(WATCHDOG, drained)
            .await
            .expect("watchdog: the drain never returned");
        assert!(
            finish_detached("owned probe: late", &operations, |_| async { Ok(()) })
                .await
                .is_err()
        );
    }

    /// A drain that keeps waiting reports, every 30 s, what it still waits for, and goes on waiting
    /// until the operation ended.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_slow_drain_reports_what_it_waits_for_and_keeps_waiting() {
        const LABEL: &str = "owned probe: slow drain";
        let operations = Arc::new(Operations::new(LABEL.to_string()));
        let ticket = operations.admit("stalled approval").unwrap();
        let drain = tokio::spawn({
            let operations = operations.clone();
            async move { operations.close().await }
        });
        // Time is paused: it advances only while every task waits, so the drain's report deadlines
        // pass one after another, deterministically.
        tokio::time::sleep(DRAIN_REPORT_EVERY * 2 + Duration::from_secs(1)).await;
        assert!(
            !drain.is_finished(),
            "the drain gave up on a running operation"
        );
        assert_eq!(
            test_hooks::slow_drain_reports(LABEL),
            vec![vec!["stalled approval"], vec!["stalled approval"]]
        );
        drop(ticket);
        joined(drain).await.unwrap();
    }

    async fn joined<T>(task: tokio::task::JoinHandle<T>) -> Result<T, tokio::task::JoinError> {
        tokio::time::timeout(WATCHDOG, task)
            .await
            .expect("watchdog: the task never finished")
    }
}
