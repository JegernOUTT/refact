use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::mpsc;

use anyhow::Result;
use log::trace;

use crate::types::{CallId, Response};

use super::ConnectionClosed;

trait IdentifiableResponse {
    fn call_id(&self) -> CallId;
}

pub(super) type ReplyWaker = Arc<dyn Fn() + Send + Sync>;

struct WaitingCall {
    sender: mpsc::Sender<Result<Response>>,
    wake: Option<ReplyWaker>,
}

pub struct WaitingCallRegistry {
    calls: Mutex<HashMap<CallId, WaitingCall>>,
}

impl std::fmt::Debug for WaitingCallRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitingCallRegistry")
            .finish_non_exhaustive()
    }
}

impl WaitingCall {
    fn deliver(self, reply: Result<Response>) {
        if self.sender.send(reply).is_ok() {
            if let Some(wake) = self.wake {
                wake();
            }
        }
    }
}

impl IdentifiableResponse for Response {
    fn call_id(&self) -> CallId {
        self.call_id
    }
}

impl Default for WaitingCallRegistry {
    fn default() -> Self {
        let calls = Mutex::new(HashMap::new());

        Self {
            calls,
        }
    }
}

impl WaitingCallRegistry {
    #[cfg(test)]
    pub(super) fn calls_len(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    pub fn new() -> Self {
        Default::default()
    }

    pub fn resolve_call(&self, response: Response) -> Result<()> {
        trace!("Resolving call");
        let waiting_call_tx = self.calls.lock().unwrap().remove(&response.call_id());
        // Timed-out/cancelled calls and their late replies are deliberately ignored.
        if let Some(waiter) = waiting_call_tx {
            waiter.deliver(Ok(response));
        }
        Ok(())
    }

    pub fn register_call(&self, call_id: CallId) -> mpsc::Receiver<Result<Response>> {
        self.register_call_with_waker(call_id, None)
    }

    pub(super) fn register_call_with_waker(
        &self,
        call_id: CallId,
        wake: Option<ReplyWaker>,
    ) -> mpsc::Receiver<Result<Response>> {
        let (tx, rx) = mpsc::channel::<Result<Response>>();
        let mut calls = self.calls.lock().unwrap();
        calls.insert(
            call_id,
            WaitingCall {
                sender: tx,
                wake,
            },
        );
        trace!("registered {call_id:?}");
        rx
    }

    pub fn unregister_call(&self, call_id: CallId) {
        trace!("Deregistering call");
        let mut calls = self.calls.lock().unwrap();
        calls.remove(&call_id);
    }

    // TODO: make it so we can pass in whatever error we want here
    // to make it less dependent on browser::transport
    pub fn cancel_outstanding_method_calls(&self) {
        trace!("Cancelling outstanding method calls");
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        for (_, waiter) in calls {
            waiter.deliver(Err(ConnectionClosed {}.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn wakes_only_opted_in_waiters_after_delivery_or_cancellation() {
        let registry = Arc::new(WaitingCallRegistry::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let wake: ReplyWaker = Arc::new({
            let calls = calls.clone();
            let registry = Arc::downgrade(&registry);
            move || {
                assert!(registry.upgrade().unwrap().calls.try_lock().is_ok());
                calls.fetch_add(1, Ordering::Relaxed);
            }
        });
        let ordinary = registry.register_call(1);
        let completed = registry.register_call_with_waker(2, Some(wake.clone()));
        let cancelled = registry.register_call_with_waker(3, Some(wake.clone()));
        let retired = registry.register_call_with_waker(4, Some(wake));
        registry.unregister_call(4);
        for call_id in [1, 4, 2, 2] {
            registry
                .resolve_call(Response {
                    call_id,
                    result: Some(json!({})),
                    error: None,
                })
                .unwrap();
        }
        assert!(ordinary.try_recv().unwrap().is_ok());
        assert!(completed.try_recv().unwrap().is_ok());
        assert!(retired.try_recv().is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        registry.cancel_outstanding_method_calls();
        assert!(
            cancelled
                .try_recv()
                .unwrap()
                .unwrap_err()
                .is::<ConnectionClosed>()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn register_and_receive_calls() {
        env_logger::try_init().unwrap_or(());

        let waiting_calls = WaitingCallRegistry::new();

        let call_rx = waiting_calls.register_call(431);
        let resp = Response {
            call_id: 431,
            result: Some(json! {true}),
            error: None,
        };
        let resp_clone = resp.clone();

        let call_rx2 = waiting_calls.register_call(123);
        let resp2 = Response {
            call_id: 123,
            result: Some(json! {false}),
            error: None,
        };
        let cloned_resp = resp2.clone();

        waiting_calls.resolve_call(resp).unwrap();
        waiting_calls.resolve_call(resp2).unwrap();

        // note how they're in reverse order to that in which they were called!
        assert_eq!(cloned_resp, call_rx2.recv().unwrap().unwrap());
        assert_eq!(resp_clone, call_rx.recv().unwrap().unwrap());
    }
}
