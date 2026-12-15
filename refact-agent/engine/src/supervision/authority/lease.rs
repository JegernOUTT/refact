use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};

#[cfg(test)]
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LeaseError {
    Closed,
    AtCapacity,
    Poisoned,
}

#[derive(Default)]
struct State {
    closed: bool,
    active: usize,
}

impl State {
    fn admit(&mut self) -> Result<(), LeaseError> {
        self.active = self.active.checked_add(1).ok_or(LeaseError::AtCapacity)?;
        Ok(())
    }
}

pub(super) struct MandateLease {
    state: Mutex<State>,
    #[cfg(test)]
    drained: Notify,
}

#[cfg(test)]
#[must_use = "hold the permit for exactly the admitted synchronous consume"]
pub(super) struct Permit(Arc<MandateLease>);

#[cfg(test)]
#[must_use = "await the drain to confirm all admitted permits have been released"]
pub(super) struct Drain(Arc<MandateLease>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PollAtClose {
    NeverAdmitted,
    Active,
    AdmittedNotPolling,
}

pub(super) struct PollObservation {
    lease: Arc<MandateLease>,
    admitted: AtomicBool,
    active_until_close: AtomicBool,
}

#[must_use = "hold the permit for exactly one admitted future poll"]
pub(super) struct PollPermit<'a>(&'a PollObservation);

impl MandateLease {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            #[cfg(test)]
            drained: Notify::new(),
        })
    }

    #[cfg(test)]
    pub(super) fn try_enter(self: &Arc<Self>) -> Result<Permit, LeaseError> {
        let admitted = self.lock_open().and_then(|mut state| state.admit());
        if admitted == Err(LeaseError::Poisoned) {
            self.drained.notify_waiters();
        }
        admitted?;
        Ok(Permit(Arc::clone(self)))
    }

    pub(super) fn observe_poll(self: &Arc<Self>) -> PollObservation {
        PollObservation {
            lease: Arc::clone(self),
            admitted: AtomicBool::new(false),
            active_until_close: AtomicBool::new(false),
        }
    }

    pub(super) fn close_metadata(&self) {
        // This runs inside LIVE, sometimes with a chat lock also held. Even
        // poison must not wake a waiter here or make the lease admissible again.
        match self.state.lock() {
            Ok(mut state) => state.closed = true,
            Err(mut poisoned) => poisoned.get_mut().closed = true,
        }
    }

    #[cfg(test)]
    pub(super) fn close(self: &Arc<Self>) -> Drain {
        self.close_metadata();
        if self.state.is_poisoned() {
            self.drained.notify_waiters();
        }
        Drain(Arc::clone(self))
    }

    fn lock_open(&self) -> Result<MutexGuard<'_, State>, LeaseError> {
        let state = self.lock_state()?;
        if state.closed {
            return Err(LeaseError::Closed);
        }
        Ok(state)
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, State>, LeaseError> {
        self.state.lock().map_err(|_| LeaseError::Poisoned)
    }

    fn leave(&self, poll: Option<&PollObservation>) {
        let Ok(mut state) = self.lock_state() else {
            #[cfg(test)]
            self.drained.notify_waiters();
            return;
        };
        if !state.closed {
            if let Some(poll) = poll {
                poll.active_until_close.store(false, Relaxed);
            }
        }
        state.active -= 1;
        #[cfg(test)]
        {
            let drained_now = state.closed && state.active == 0;
            drop(state);
            if drained_now {
                self.drained.notify_waiters();
            }
        }
    }
}

impl PollObservation {
    pub(super) fn try_enter(&self) -> Result<PollPermit<'_>, LeaseError> {
        let mut state = self.lease.lock_open()?;
        if self.active_until_close.load(Relaxed) {
            return Err(LeaseError::AtCapacity);
        }
        state.admit()?;
        self.admitted.store(true, Relaxed);
        self.active_until_close.store(true, Relaxed);
        Ok(PollPermit(self))
    }

    pub(super) fn at_close(&self) -> Result<Option<PollAtClose>, LeaseError> {
        let state = self.lease.lock_state()?;
        if !state.closed {
            return Ok(None);
        }
        Ok(Some(if self.active_until_close.load(Relaxed) {
            PollAtClose::Active
        } else if self.admitted.load(Relaxed) {
            PollAtClose::AdmittedNotPolling
        } else {
            PollAtClose::NeverAdmitted
        }))
    }
}

#[cfg(test)]
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.leave(None);
    }
}

impl Drop for PollPermit<'_> {
    fn drop(&mut self) {
        self.0.lease.leave(Some(self.0));
    }
}

#[cfg(test)]
impl Drain {
    pub(super) async fn wait(&self) -> Result<(), LeaseError> {
        loop {
            let changed = self.0.drained.notified();
            {
                let state = self.0.lock_state()?;
                if state.closed && state.active == 0 {
                    return Ok(());
                }
            }
            changed.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::future::{poll_fn, Future};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::pin::pin;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    const BOUND: Duration = Duration::from_secs(5);

    struct WakeSignal(Sender<()>);

    impl Wake for WakeSignal {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    fn wake_signal() -> (Waker, Receiver<()>) {
        let (tx, rx) = mpsc::channel();
        (Waker::from(Arc::new(WakeSignal(tx))), rx)
    }

    fn assert_drained(drain: &Drain, expected: Result<(), LeaseError>) {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert_eq!(pin!(drain.wait()).poll(&mut cx), Poll::Ready(expected));
    }

    #[test]
    fn close_joins_all_admitted_permits_without_blocking_unrelated_lease() {
        let lease = MandateLease::new();
        let (progress_tx, progress_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let consuming = Arc::clone(&lease);
        let worker = std::thread::spawn(move || {
            let first = consuming.try_enter().unwrap();
            let second = consuming.try_enter().unwrap();
            progress_tx.send(()).unwrap();
            release_rx.recv_timeout(BOUND).unwrap();
            drop(first);
            progress_tx.send(()).unwrap();
            release_rx.recv_timeout(BOUND).unwrap();
            drop(second);
            progress_tx.send(()).unwrap();
        });
        progress_rx.recv_timeout(BOUND).unwrap();

        let first = lease.close();
        assert!(matches!(lease.try_enter(), Err(LeaseError::Closed)));
        let second = lease.close();
        let mut first_wait = pin!(first.wait());
        let mut second_wait = pin!(second.wait());
        let (first_waker, first_woken) = wake_signal();
        let (second_waker, second_woken) = wake_signal();
        let mut first_cx = Context::from_waker(&first_waker);
        let mut second_cx = Context::from_waker(&second_waker);
        assert!(first_wait.as_mut().poll(&mut first_cx).is_pending());
        assert!(second_wait.as_mut().poll(&mut second_cx).is_pending());

        release_tx.send(()).unwrap();
        progress_rx.recv_timeout(BOUND).unwrap();
        assert!(first_wait.as_mut().poll(&mut first_cx).is_pending());
        assert!(second_wait.as_mut().poll(&mut second_cx).is_pending());
        let unrelated = MandateLease::new();
        drop(unrelated.try_enter().unwrap());
        assert_drained(&unrelated.close(), Ok(()));

        release_tx.send(()).unwrap();
        first_woken.recv_timeout(BOUND).unwrap();
        second_woken.recv_timeout(BOUND).unwrap();
        progress_rx.recv_timeout(BOUND).unwrap();
        worker.join().unwrap();
        assert_eq!(first_wait.poll(&mut first_cx), Poll::Ready(Ok(())));
        assert_eq!(second_wait.poll(&mut second_cx), Poll::Ready(Ok(())));

        let late_one = lease.close();
        let late_two = lease.close();
        drop(lease);
        assert_drained(&late_one, Ok(()));
        assert_drained(&late_two, Ok(()));
    }

    #[test]
    fn close_before_enter_rejects_even_a_handle_obtained_before_close() {
        let lease = MandateLease::new();
        let stale_lookup = Arc::clone(&lease);
        drop(lease.close());
        assert!(matches!(stale_lookup.try_enter(), Err(LeaseError::Closed)));
        assert_drained(&stale_lookup.close(), Ok(()));
    }

    #[test]
    fn pending_poll_retains_admission_after_zero_active_permits_and_repeated_close() {
        let lease = MandateLease::new();
        let idle = lease.observe_poll();
        let never = lease.observe_poll();
        let polls = Cell::new(0);
        let mut future = pin!(poll_fn(|_| {
            assert!(lease.state.try_lock().is_ok());
            polls.set(polls.get() + 1);
            Poll::<()>::Pending
        }));
        let mut fenced = pin!(poll_fn(|cx| match idle.try_enter() {
            Ok(_permit) => future.as_mut().poll(cx).map(Ok),
            Err(error) => Poll::Ready(Err(error)),
        }));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert_eq!(idle.at_close(), Ok(None));
        assert!(fenced.as_mut().poll(&mut cx).is_pending());
        assert!(fenced.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 2);
        drop(lease.try_enter().unwrap());

        let drain = lease.close();
        assert_drained(&drain, Ok(()));
        assert_eq!(idle.at_close(), Ok(Some(PollAtClose::AdmittedNotPolling)));
        assert_eq!(never.at_close(), Ok(Some(PollAtClose::NeverAdmitted)));
        assert_eq!(fenced.poll(&mut cx), Poll::Ready(Err(LeaseError::Closed)));
        assert!(matches!(never.try_enter(), Err(LeaseError::Closed)));
        assert_eq!(polls.get(), 2);

        assert_drained(&lease.close(), Ok(()));
        assert_eq!(idle.at_close(), Ok(Some(PollAtClose::AdmittedNotPolling)));
        assert_eq!(never.at_close(), Ok(Some(PollAtClose::NeverAdmitted)));
    }

    #[test]
    fn active_poll_at_close_remains_observed_after_drain_and_is_isolated() {
        let lease = MandateLease::new();
        let active = Arc::new(lease.observe_poll());
        let idle = lease.observe_poll();
        let never = lease.observe_poll();
        let unrelated = MandateLease::new();
        let other_poll = unrelated.observe_poll();
        let (waker, woken) = wake_signal();
        let mut cx = Context::from_waker(&waker);
        {
            let _permit = idle.try_enter().unwrap();
            assert!(pin!(std::future::pending::<()>())
                .poll(&mut cx)
                .is_pending());
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker_observation = Arc::clone(&active);
        let worker = std::thread::spawn(move || {
            let mut future = pin!(poll_fn(|_| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(BOUND).unwrap();
                Poll::<()>::Pending
            }));
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let _permit = worker_observation.try_enter().unwrap();
            assert!(future.as_mut().poll(&mut cx).is_pending());
        });
        entered_rx.recv_timeout(BOUND).unwrap();

        assert!(matches!(active.try_enter(), Err(LeaseError::AtCapacity)));
        let drain = lease.close();
        let mut waiting = pin!(drain.wait());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert_eq!(idle.at_close(), Ok(Some(PollAtClose::AdmittedNotPolling)));
        assert_eq!(never.at_close(), Ok(Some(PollAtClose::NeverAdmitted)));
        drop(other_poll.try_enter().unwrap());
        assert_eq!(other_poll.at_close(), Ok(None));

        release_tx.send(()).unwrap();
        woken.recv_timeout(BOUND).unwrap();
        worker.join().unwrap();
        assert_eq!(waiting.poll(&mut cx), Poll::Ready(Ok(())));
        assert_eq!(active.at_close(), Ok(Some(PollAtClose::Active)));
        assert_drained(&lease.close(), Ok(()));
        assert_eq!(active.at_close(), Ok(Some(PollAtClose::Active)));
        assert!(matches!(active.try_enter(), Err(LeaseError::Closed)));
    }

    #[test]
    fn dropping_poll_observations_leaves_no_lease_owned_history() {
        let lease = MandateLease::new();
        let weak = Arc::downgrade(&lease);
        for _ in 0..256 {
            let observation = lease.observe_poll();
            drop(observation.try_enter().unwrap());
            drop(observation);
            assert_eq!(Arc::strong_count(&lease), 1);
        }
        let fresh = lease.observe_poll();
        let drain = lease.close();
        assert_drained(&drain, Ok(()));
        assert_eq!(fresh.at_close(), Ok(Some(PollAtClose::NeverAdmitted)));
        drop(fresh);
        drop(drain);
        drop(lease);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn dropping_a_waiter_does_not_own_or_cancel_the_drain() {
        let lease = MandateLease::new();
        let permit = lease.try_enter().unwrap();
        {
            let drain = lease.close();
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            assert!(pin!(drain.wait()).poll(&mut cx).is_pending());
        }
        drop(permit);
        assert_drained(&lease.close(), Ok(()));
    }

    #[test]
    fn unwinding_a_consume_releases_its_permit_without_poisoning_the_gate() {
        let lease = MandateLease::new();
        let panic = catch_unwind(AssertUnwindSafe(|| {
            let _permit = lease.try_enter().unwrap();
            panic!("consume unwound");
        }));
        assert!(panic.is_err());
        drop(lease.try_enter().unwrap());
        assert_drained(&lease.close(), Ok(()));
    }

    #[test]
    fn poison_refuses_admission_and_does_not_certify_drained_work() {
        let lease = MandateLease::new();
        let poll = lease.observe_poll();
        drop(poll.try_enter().unwrap());
        let permit = lease.try_enter().unwrap();
        let drain = lease.close();
        let mut waiting = pin!(drain.wait());
        let (waker, woken) = wake_signal();
        let mut cx = Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());

        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _state = lease.state.lock().unwrap();
            panic!("poison the metadata lock");
        }))
        .is_err());
        assert!(matches!(lease.try_enter(), Err(LeaseError::Poisoned)));
        woken.recv_timeout(BOUND).unwrap();
        assert_eq!(
            waiting.poll(&mut cx),
            Poll::Ready(Err(LeaseError::Poisoned))
        );
        assert!(matches!(poll.try_enter(), Err(LeaseError::Poisoned)));
        assert_eq!(poll.at_close(), Err(LeaseError::Poisoned));
        drop(permit);
        assert_drained(&lease.close(), Err(LeaseError::Poisoned));
    }

    #[test]
    fn metadata_close_and_poll_checks_do_not_wake_under_poison() {
        let lease = MandateLease::new();
        let poll = lease.observe_poll();
        let _active = poll.try_enter().unwrap();
        let drain = Drain(lease.clone());
        let mut waiting = pin!(drain.wait());
        let (waker, woken) = wake_signal();
        let mut cx = Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());

        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _state = lease.state.lock().unwrap();
            panic!("poison the metadata lock");
        }))
        .is_err());

        lease.close_metadata();
        assert!(matches!(poll.try_enter(), Err(LeaseError::Poisoned)));
        assert_eq!(poll.at_close(), Err(LeaseError::Poisoned));
        assert!(woken.try_recv().is_err());
        drop(lease.close());
        woken.recv_timeout(BOUND).unwrap();
        assert_eq!(
            waiting.poll(&mut cx),
            Poll::Ready(Err(LeaseError::Poisoned))
        );
    }

    #[test]
    fn permit_count_overflow_does_not_change_admission_state() {
        let lease = MandateLease::new();
        let poll = lease.observe_poll();
        let permit = lease.try_enter().unwrap();
        lease.state.lock().unwrap().active = usize::MAX;
        assert!(matches!(lease.try_enter(), Err(LeaseError::AtCapacity)));
        assert!(matches!(poll.try_enter(), Err(LeaseError::AtCapacity)));
        {
            let mut state = lease.state.lock().unwrap();
            assert_eq!(state.active, usize::MAX);
            assert!(!state.closed);
            state.active = 1;
        }
        let drain = lease.close();
        assert_eq!(poll.at_close(), Ok(Some(PollAtClose::NeverAdmitted)));
        drop(permit);
        assert_drained(&drain, Ok(()));
    }
}
