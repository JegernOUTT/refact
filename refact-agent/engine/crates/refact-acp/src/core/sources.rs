//! Every topic a session follows, in one stream.

use std::collections::HashMap;
use std::hash::Hash;

use futures::stream::{BoxStream, SelectAll};
use futures::{FutureExt, StreamExt};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::backend::{Frame, Subscription};

/// Subscriptions by key. A key holds at most one; its frames keep their order.
pub(super) struct Sources<K> {
    streams: SelectAll<BoxStream<'static, (K, u64, Frame)>>,
    open: HashMap<K, (u64, DropGuard)>,
    next: u64,
}

impl<K: Clone + Eq + Hash + Send + 'static> Sources<K> {
    pub(super) fn new() -> Self {
        Self {
            streams: SelectAll::new(),
            open: HashMap::new(),
            next: 0,
        }
    }

    /// Replaces an earlier subscription of the same key.
    pub(super) fn follow(&mut self, key: K, subscription: Subscription) {
        self.next += 1;
        let serial = self.next;
        let token = CancellationToken::new();
        let tag = key.clone();
        self.streams.push(
            subscription
                .map(move |frame| (tag.clone(), serial, frame))
                .take_until(token.clone().cancelled_owned())
                .boxed(),
        );
        self.open.insert(key, (serial, token.drop_guard()));
    }

    pub(super) fn drop_source(&mut self, key: &K) {
        self.open.remove(key);
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.open.retain(|key, _| keep(key));
    }

    pub(super) fn follows(&self, key: &K) -> bool {
        self.open.contains_key(key)
    }

    /// The next frame. Waits forever when nothing is followed.
    pub(super) async fn next(&mut self) -> (K, Frame) {
        loop {
            match self.streams.next().await {
                Some((key, serial, frame)) => {
                    // A frame may already be on its way when its subscription is replaced.
                    if self.open.get(&key).is_some_and(|(open, _)| *open == serial) {
                        return (key, frame);
                    }
                }
                None => std::future::pending().await,
            }
        }
    }

    /// A frame that is there already.
    pub(super) fn ready(&mut self) -> Option<(K, Frame)> {
        self.next().now_or_never()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;

    fn channel() -> (mpsc::UnboundedSender<Frame>, Subscription) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let stream = futures::stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|frame| (frame, receiver))
        });
        (sender, Subscription::new(stream))
    }

    #[tokio::test]
    async fn a_replaced_or_dropped_subscription_is_silent() {
        let mut sources = Sources::new();
        assert!(sources.ready().is_none());
        let (old, subscription) = channel();
        sources.follow("chat", subscription);
        old.send(Frame::Delta(json!(1))).unwrap();
        let (new, subscription) = channel();
        sources.follow("chat", subscription);
        new.send(Frame::Delta(json!(2))).unwrap();
        assert_eq!(sources.next().await, ("chat", Frame::Delta(json!(2))));
        assert!(sources.ready().is_none());
        assert!(old.is_closed());

        new.send(Frame::Delta(json!(3))).unwrap();
        sources.drop_source(&"chat");
        assert!(!sources.follows(&"chat"));
        assert!(sources.ready().is_none());
        assert!(new.is_closed());
    }
}
