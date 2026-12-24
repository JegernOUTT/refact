//! Parts of the core that stand on their own.

pub mod catalog;
pub mod editor;
pub mod mcp;
pub mod seen;
pub mod sessions;

use std::time::Duration;

use futures::StreamExt;
use serde_json::Value;

use crate::backend::{BackendError, Closed, Frame, Subscription, Topic};
use crate::engine::Engine;

/// How long the engine may take to describe something it already has.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(30);

/// The topic's state as it is now.
async fn read_topic(engine: &Engine, topic: Topic) -> Result<Value, BackendError> {
    first_snapshot(&mut engine.subscribe(topic)).await
}

async fn first_snapshot(frames: &mut Subscription) -> Result<Value, BackendError> {
    let first = async {
        while let Some(frame) = frames.next().await {
            match frame {
                Frame::Snapshot(state) => return Ok(state),
                Frame::Closed(reason) => return Err(closed(reason)),
                Frame::Delta(_) | Frame::Stale(_) => {}
            }
        }
        Err(connection_ended())
    };
    tokio::time::timeout(SNAPSHOT_WAIT, first)
        .await
        .unwrap_or_else(|_| {
            Err(BackendError::Unavailable(
                "Refact did not answer in time. Try again.".into(),
            ))
        })
}

fn connection_ended() -> BackendError {
    BackendError::Unavailable("Refact closed the connection".into())
}

fn closed(reason: Closed) -> BackendError {
    BackendError::Unavailable(match reason {
        Closed::NotFound => "Refact has closed this chat. Open it again.".into(),
        Closed::Ended(reason) => reason,
    })
}

/// Runs asynchronous tests, which fail within seconds instead of hanging.
#[cfg(test)]
mod bounded {
    use std::future::Future;
    use std::time::Duration;

    use tokio::runtime::Builder;
    use tokio::time::timeout;

    pub fn run(test: impl Future<Output = ()>) {
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(finish(test, Duration::from_secs(20)));
    }

    /// Like [`run`] on a clock that jumps to the next timer whenever nothing else is left to do, so
    /// that a test which waits for nothing reaches the limit at once.
    pub fn run_paused(test: impl Future<Output = ()>) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(finish(test, Duration::from_secs(24 * 60 * 60)));
    }

    async fn finish(test: impl Future<Output = ()>, limit: Duration) {
        assert!(
            timeout(limit, test).await.is_ok(),
            "the test waits for something that never comes"
        );
    }
}
