use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{Arc, Weak},
};
use tokio::sync::Mutex;
use crate::app_state::AppState;
use super::types::ChatSession;

type Work = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Kind {
    Activity,
    Reaction,
    ChatStarted,
    Streaming,
    CodeMode,
}

#[derive(Default)]
pub(crate) struct Observations {
    running: bool,
    pending: std::sync::Mutex<VecDeque<(Kind, Work)>>,
}

impl Observations {
    fn replace(&mut self, kind: Kind, work: Work) {
        let pending = self
            .pending
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        pending.retain(|(queued, _)| *queued != kind);
        pending.push_back((kind, work));
    }
}

pub(super) fn publish(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    live: &mut ChatSession,
    kind: Kind,
    work: impl Future<Output = ()> + Send + 'static,
) {
    live.observations.replace(kind, Box::pin(work));
    if !live.observations.running {
        live.observations.running = true;
        tokio::spawn(drain(
            app.clone(),
            Arc::downgrade(session),
            live.chat_id.clone(),
        ));
    }
}

async fn drain(app: AppState, owner: Weak<Mutex<ChatSession>>, chat_id: String) {
    loop {
        let Some(session) = owner.upgrade() else {
            return;
        };
        let current = app.chat.sessions.read().await.get(&chat_id).cloned();
        let work = {
            let mut live = session.lock().await;
            if live.closed
                || app.gcx.shutdown.is_cancelled()
                || !current
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &session))
            {
                live.observations = Observations::default();
                return;
            }
            match live
                .observations
                .pending
                .get_mut()
                .unwrap_or_else(|error| error.into_inner())
                .pop_front()
            {
                Some((_, work)) => work,
                None => {
                    live.observations.running = false;
                    return;
                }
            }
        };
        drop(session);
        drop(current);
        tokio::select! {
            _ = app.gcx.shutdown.cancelled() => return,
            _ = work => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn pending_observations_keep_only_the_latest_of_each_kind() {
        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel();
        let mut pending = Observations::default();
        for value in 0..100 {
            let send = send.clone();
            pending.replace(
                Kind::Streaming,
                Box::pin(async move {
                    send.send(value).unwrap();
                }),
            );
        }
        pending.replace(
            Kind::ChatStarted,
            Box::pin(async move {
                send.send(100).unwrap();
            }),
        );
        let pending = pending.pending.into_inner().unwrap();
        assert_eq!(pending.len(), 2);
        for (_, work) in pending {
            work.await;
        }
        assert_eq!(receive.try_recv().unwrap(), 99);
        assert_eq!(receive.try_recv().unwrap(), 100);
        assert!(receive.try_recv().is_err());
    }
}
