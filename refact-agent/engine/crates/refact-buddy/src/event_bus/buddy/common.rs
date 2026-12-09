use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use refact_runtime_api::event_bus::{GapReason, Topic, TopicKey};
use serde::Serialize;

use crate::event_bus::hub::{Partition, PublishError};
use crate::event_bus_core::project_key;
use crate::global_context::GlobalContext;

/// Buddy's event-bus topic tasks of one engine. They live in Buddy's state in the engine's
/// `BuddySlot` (`crate::buddy::slot::bus_tasks`), so they are dropped, and aborted, with it.
#[derive(Default)]
pub(crate) struct BuddyBusTasks {
    tasks: Mutex<tokio::task::JoinSet<()>>,
}

impl BuddyBusTasks {
    pub(crate) fn spawn(&self, future: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.lock().spawn(future);
    }
}

pub(crate) const SCHEMA_VERSION: u8 = 1;
pub(crate) const COALESCE: Duration = Duration::from_millis(150);

#[derive(Serialize)]
struct Snapshot<'a, T: Serialize> {
    schema_version: u8,
    revision: u64,
    #[serde(flatten)]
    body: &'a T,
}

#[derive(Serialize)]
struct Delta<'a, D: Serialize> {
    schema_version: u8,
    revision: u64,
    event: &'a D,
}

struct WriterState {
    revision: u64,
    last: Option<Vec<u8>>,
}

pub(crate) struct TopicWriter {
    topic: Topic,
    state: Mutex<WriterState>,
}

impl TopicWriter {
    pub(crate) fn new(topic: Topic) -> Self {
        Self {
            topic,
            state: Mutex::new(WriterState {
                revision: 0,
                last: None,
            }),
        }
    }

    pub(crate) fn key(&self, gcx: &GlobalContext) -> TopicKey {
        project_key(gcx, self.topic)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.state.lock().revision
    }

    pub(crate) fn replace<T: Serialize>(
        &self,
        gcx: &GlobalContext,
        body: &T,
    ) -> Result<bool, PublishError> {
        let bytes = serde_json::to_vec(body).map_err(|_| PublishError::Encode)?;
        let mut state = self.state.lock();
        if state.last.as_deref() == Some(bytes.as_slice()) {
            return Ok(false);
        }
        let revision = state.revision + 1;
        gcx.event_bus.replace(
            Partition::Project,
            self.key(gcx),
            &Snapshot {
                schema_version: SCHEMA_VERSION,
                revision,
                body,
            },
        )?;
        state.revision = revision;
        state.last = Some(bytes);
        Ok(true)
    }

    pub(crate) fn publish<T: Serialize, D: Serialize>(
        &self,
        gcx: &GlobalContext,
        body: &T,
        event: &D,
    ) -> Result<bool, PublishError> {
        let bytes = serde_json::to_vec(body).map_err(|_| PublishError::Encode)?;
        let mut state = self.state.lock();
        let revision = state.revision + 1;
        gcx.event_bus.publish(
            Partition::Project,
            self.key(gcx),
            &Snapshot {
                schema_version: SCHEMA_VERSION,
                revision,
                body,
            },
            Some(&Delta {
                schema_version: SCHEMA_VERSION,
                revision,
                event,
            }),
        )?;
        state.revision = revision;
        state.last = Some(bytes);
        Ok(true)
    }

    pub(crate) fn fail(&self, gcx: &GlobalContext) {
        let mut state = self.state.lock();
        state.last = None;
        gcx.event_bus
            .invalidate(Partition::Project, self.key(gcx), GapReason::SourceLag);
        tracing::warn!(
            topic = self.topic.name(),
            "buddy projection could not be published"
        );
    }

    pub(crate) fn reset(&self, gcx: &GlobalContext, reason: GapReason) {
        let mut state = self.state.lock();
        state.last = None;
        gcx.event_bus
            .invalidate(Partition::Project, self.key(gcx), reason);
    }
}

pub(crate) fn shutdown(gcx: &GlobalContext) -> bool {
    gcx.shutdown_flag.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn weak(gcx: &Arc<GlobalContext>) -> std::sync::Weak<GlobalContext> {
    Arc::downgrade(gcx)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::time::Duration;

    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, ControlRequest, Cursor, DataEnvelope, ErrorCode, Interest,
        Scope, WireRecord,
    };

    use super::*;
    use crate::event_bus::hub::{Connection, Principal};
    use crate::event_bus::validate_project_key;
    use crate::event_bus_core::{identity, project_id};

    pub(crate) struct Probe {
        conn: Connection,
        id: String,
        principal: Principal,
        next_request: u64,
    }

    impl Probe {
        pub(crate) async fn open(gcx: &Arc<GlobalContext>, principal: &str) -> Self {
            let principal = Principal::new(principal.into());
            let mut conn = gcx
                .event_bus
                .open(principal.clone(), identity(gcx))
                .expect("connection slot");
            let Some(WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Hello(hello),
                ..
            })) = conn.next().await
            else {
                panic!("hello must be the first record");
            };
            Self {
                conn,
                id: hello.connection_id,
                principal,
                next_request: 1,
            }
        }

        pub(crate) async fn subscribe(
            &mut self,
            gcx: &Arc<GlobalContext>,
            topics: &[Topic],
        ) -> Result<(), ErrorCode> {
            self.subscribe_scoped(gcx, topics, project_id(gcx)).await
        }

        pub(crate) async fn subscribe_scoped(
            &mut self,
            gcx: &Arc<GlobalContext>,
            topics: &[Topic],
            project: &str,
        ) -> Result<(), ErrorCode> {
            let replace = topics
                .iter()
                .map(|topic| Interest {
                    topic: *topic,
                    scope: Scope::project(project),
                    cursor: None,
                    credits: None,
                })
                .collect();
            self.replace(gcx, replace)
        }

        pub(crate) fn resume(
            &mut self,
            gcx: &Arc<GlobalContext>,
            topic: Topic,
            cursor: Cursor,
        ) -> Result<(), ErrorCode> {
            self.replace(
                gcx,
                vec![Interest {
                    topic,
                    scope: Scope::project(project_id(gcx)),
                    cursor: Some(cursor),
                    credits: None,
                }],
            )
        }

        fn replace(
            &mut self,
            gcx: &Arc<GlobalContext>,
            replace: Vec<Interest>,
        ) -> Result<(), ErrorCode> {
            let expected = project_id(gcx).to_owned();
            let request = ControlRequest {
                connection_id: self.id.clone(),
                request_id: self.next_request,
                replace: Some(replace),
                reset: None,
            };
            self.next_request += 1;
            gcx.event_bus.commit(&self.principal, request, |key| {
                validate_project_key(key, &expected)?;
                Ok(Partition::Project)
            })?;
            Ok(())
        }

        pub(crate) async fn next_data(&mut self) -> DataEnvelope {
            loop {
                match self.conn.next().await.expect("connection stays open") {
                    WireRecord::Data(data) => return data,
                    WireRecord::Control(_) => continue,
                }
            }
        }

        pub(crate) async fn next_data_within(&mut self, wait: Duration) -> Option<DataEnvelope> {
            tokio::time::timeout(wait, self.next_data()).await.ok()
        }

        pub(crate) async fn next_control(&mut self) -> ControlRecord {
            loop {
                match self.conn.next().await.expect("connection stays open") {
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::Heartbeat(_),
                        ..
                    }) => continue,
                    WireRecord::Control(control) => return control.record,
                    WireRecord::Data(_) => continue,
                }
            }
        }
    }

    #[tokio::test]
    async fn writer_deduplicates_identical_bodies_and_numbers_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let writer = TopicWriter::new(Topic::BuddyState);
        let mut probe = Probe::open(&gcx, "probe").await;
        probe.subscribe(&gcx, &[Topic::BuddyState]).await.unwrap();
        assert_eq!(
            probe.next_data().await.data_type,
            refact_runtime_api::event_bus::DataType::Unavailable
        );
        assert!(writer.replace(&gcx, &serde_json::json!({"a": 1})).unwrap());
        let first = probe.next_data().await;
        assert_eq!(first.payload["revision"], 1);
        assert_eq!(first.payload["schema_version"], 1);
        assert_eq!(first.payload["a"], 1);
        assert!(!writer.replace(&gcx, &serde_json::json!({"a": 1})).unwrap());
        assert!(probe
            .next_data_within(Duration::from_millis(100))
            .await
            .is_none());
        assert!(writer.replace(&gcx, &serde_json::json!({"a": 2})).unwrap());
        let second = probe.next_data().await;
        assert_eq!(second.payload["revision"], 2);
        assert_eq!(second.payload["a"], 2);
        assert_eq!(writer.revision(), 2);
    }

    #[tokio::test]
    async fn a_late_subscriber_gets_only_the_latest_cached_snapshot_without_new_work() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let writer = TopicWriter::new(Topic::BuddyWork);
        writer.replace(&gcx, &serde_json::json!({"a": 1})).unwrap();
        writer.replace(&gcx, &serde_json::json!({"a": 2})).unwrap();
        let mut late = Probe::open(&gcx, "late").await;
        late.subscribe(&gcx, &[Topic::BuddyWork]).await.unwrap();
        let frame = late.next_data().await;
        assert_eq!(frame.payload["revision"], 2);
        assert_eq!(frame.payload["a"], 2);
        assert_eq!(writer.revision(), 2);
        assert!(late
            .next_data_within(Duration::from_millis(100))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_foreign_project_scope_is_refused_before_any_data() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let writer = TopicWriter::new(Topic::BuddyApprovals);
        writer
            .replace(&gcx, &serde_json::json!({"secret": "project-local"}))
            .unwrap();
        let mut intruder = Probe::open(&gcx, "intruder").await;
        assert_eq!(
            intruder
                .subscribe_scoped(&gcx, &[Topic::BuddyApprovals], "foreign-project")
                .await,
            Err(ErrorCode::Unauthorized)
        );
        assert!(intruder
            .next_data_within(Duration::from_millis(100))
            .await
            .is_none());
    }
}
