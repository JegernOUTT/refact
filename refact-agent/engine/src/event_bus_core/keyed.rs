use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use parking_lot::Mutex;
use refact_runtime_api::event_bus::{Cursor, ErrorCode, GapReason, Scope, Topic, TopicKey};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use super::hub::Partition;
use crate::global_context::GlobalContext;

pub(crate) const MAX_VARIANT_BYTES: usize = 512;

pub(crate) fn encode_variant(kind: &str, params: &impl Serialize) -> Option<String> {
    let json = serde_json::to_vec(params).ok()?;
    let variant = format!("{kind}-{}", URL_SAFE_NO_PAD.encode(json));
    (variant.len() <= MAX_VARIANT_BYTES).then_some(variant)
}

pub(crate) fn decode_variant<T: DeserializeOwned + Serialize>(
    variant: &str,
    kind: &str,
) -> Option<T> {
    let encoded = variant.strip_prefix(kind)?.strip_prefix('-')?;
    let params: T = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).ok()?).ok()?;
    (encode_variant(kind, &params)?.as_str() == variant).then_some(params)
}

pub(crate) fn variant(key: &TopicKey) -> Option<&str> {
    match &key.scope {
        Scope::Project {
            variant, ..
        } => variant.as_deref(),
        Scope::Daemon => None,
    }
}

pub(crate) fn chat_id(key: &TopicKey) -> Option<&str> {
    match &key.scope {
        Scope::Project {
            chat_id, ..
        } => chat_id.as_deref(),
        Scope::Daemon => None,
    }
}

pub(crate) fn resource_id(key: &TopicKey) -> Option<&str> {
    match &key.scope {
        Scope::Project {
            resource_id, ..
        } => resource_id.as_deref(),
        Scope::Daemon => None,
    }
}

pub(crate) fn scoped_key(
    gcx: &GlobalContext,
    topic: Topic,
    chat_id: Option<&str>,
    resource_id: Option<&str>,
    variant: Option<&str>,
) -> TopicKey {
    TopicKey {
        topic,
        scope: Scope::Project {
            project_id: super::project_id(gcx).into(),
            chat_id: chat_id.map(Into::into),
            resource_id: resource_id.map(Into::into),
            variant: variant.map(Into::into),
        },
    }
}

pub(crate) struct ChangeSignal(OnceLock<watch::Sender<u64>>);

impl ChangeSignal {
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }

    fn sender(&self) -> &watch::Sender<u64> {
        self.0.get_or_init(|| watch::channel(0).0)
    }

    pub(crate) fn bump(&self) {
        self.sender().send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.sender().subscribe()
    }
}

type Tasks = Mutex<Vec<(usize, JoinHandle<()>)>>;

fn tasks() -> &'static Tasks {
    static TASKS: OnceLock<Tasks> = OnceLock::new();
    TASKS.get_or_init(Default::default)
}

pub(crate) fn spawn(gcx: &Arc<GlobalContext>, task: impl Future<Output = ()> + Send + 'static) {
    let owner = Arc::as_ptr(gcx) as usize;
    let mut tasks = tasks().lock();
    tasks.retain(|(_, handle)| !handle.is_finished());
    tasks.push((owner, tokio::spawn(task)));
}

pub(crate) fn forward_watch<T: Send + Sync + 'static>(
    gcx: &Arc<GlobalContext>,
    mut source: watch::Receiver<T>,
    signal: &'static ChangeSignal,
) {
    let closed = gcx.client_state.cancellation();
    spawn(gcx, async move {
        loop {
            tokio::select! {
                _ = closed.cancelled() => return,
                changed = source.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    signal.bump();
                }
            }
        }
    });
}

pub(crate) fn forward_broadcast<T: Clone + Send + 'static>(
    gcx: &Arc<GlobalContext>,
    mut source: broadcast::Receiver<T>,
    signal: &'static ChangeSignal,
    relevant: impl Fn(&T) -> bool + Send + 'static,
) {
    let closed = gcx.client_state.cancellation();
    spawn(gcx, async move {
        loop {
            tokio::select! {
                _ = closed.cancelled() => return,
                received = source.recv() => match received {
                    Ok(item) => if relevant(&item) { signal.bump() },
                    Err(broadcast::error::RecvError::Lagged(_)) => signal.bump(),
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    });
}

pub(crate) enum Projection {
    Snapshot(Value),
    Unavailable,
    Revoked,
}

impl Projection {
    pub(crate) fn of(value: &impl Serialize) -> Self {
        serde_json::to_value(value).map_or(Self::Unavailable, Self::Snapshot)
    }
}

pub(crate) type ComputeFuture = Pin<Box<dyn Future<Output = Projection> + Send>>;
pub(crate) type Compute = Arc<dyn Fn(Arc<GlobalContext>, TopicKey) -> ComputeFuture + Send + Sync>;

pub(crate) struct Producer {
    pub(crate) owns: fn(&TopicKey) -> bool,
    pub(crate) eager: fn(&GlobalContext) -> Vec<TopicKey>,
    pub(crate) coalesce: Duration,
    pub(crate) changes: watch::Receiver<u64>,
    pub(crate) compute: Compute,
}

fn desired(gcx: &GlobalContext, producer: &Producer) -> BTreeSet<TopicKey> {
    let mut keys: BTreeSet<TopicKey> = gcx
        .event_bus
        .interests()
        .into_iter()
        .filter(|(partition, key)| *partition == Partition::Project && (producer.owns)(key))
        .map(|(_, key)| key)
        .collect();
    keys.extend((producer.eager)(gcx));
    keys
}

fn apply(gcx: &GlobalContext, key: &TopicKey, projection: Projection) {
    let hub = &gcx.event_bus;
    match projection {
        Projection::Snapshot(value) => {
            if hub
                .replace(Partition::Project, key.clone(), &value)
                .is_err()
            {
                hub.invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
                hub.topic_error(key, ErrorCode::Unavailable);
                hub.finish_remote_checkpoint(&Partition::Project, key);
            }
        }
        Projection::Unavailable => {
            hub.invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
            hub.finish_remote_checkpoint(&Partition::Project, key);
        }
        Projection::Revoked => hub.revoke_key(key),
    }
}

async fn workspace_changed(receiver: &mut Option<broadcast::Receiver<()>>) -> bool {
    match receiver {
        Some(receiver) => !matches!(
            receiver.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ),
        None => std::future::pending().await,
    }
}

pub(crate) fn spawn_producer(gcx: &Arc<GlobalContext>, mut producer: Producer) {
    let weak = Arc::downgrade(gcx);
    let closed = gcx.client_state.cancellation();
    let mut interests = gcx.event_bus.interest_changes();
    let mut workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
    spawn(gcx, async move {
        let mut published: BTreeMap<TopicKey, (u64, Option<Cursor>)> = BTreeMap::new();
        let mut generation = 0u64;
        'produce: loop {
            let Some(gcx) = weak.upgrade() else {
                return;
            };
            if gcx.shutdown_flag.load(Ordering::Relaxed) {
                return;
            }
            if producer.changes.has_changed().unwrap_or(false) {
                producer.changes.borrow_and_update();
                generation += 1;
            }
            interests.borrow_and_update();
            let wanted = desired(&gcx, &producer);
            let gone: Vec<TopicKey> = published
                .keys()
                .filter(|key| !wanted.contains(*key))
                .cloned()
                .collect();
            for key in gone {
                published.remove(&key);
                gcx.event_bus.forget(Partition::Project, &key);
            }
            for key in &wanted {
                if producer.changes.has_changed().unwrap_or(false) {
                    continue 'produce;
                }
                let current = gcx.event_bus.cursor(&Partition::Project, key);
                if published.get(key) == Some(&(generation, current))
                    && !gcx.event_bus.needs_checkpoint(&Partition::Project, key)
                {
                    continue;
                }
                let projection = tokio::select! {
                    _ = closed.cancelled() => return,
                    projection = (producer.compute)(gcx.clone(), key.clone()) => projection,
                };
                apply(&gcx, key, projection);
                let cursor = gcx.event_bus.cursor(&Partition::Project, key);
                published.insert(key.clone(), (generation, cursor));
            }
            drop(gcx);
            tokio::select! {
                _ = closed.cancelled() => return,
                changed = interests.changed() => if changed.is_err() { return; },
                changed = producer.changes.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    tokio::select! {
                        _ = closed.cancelled() => return,
                        _ = tokio::time::sleep(producer.coalesce) => {},
                    }
                    producer.changes.borrow_and_update();
                    generation += 1;
                }
                alive = workspace_changed(&mut workspace) => {
                    if !alive {
                        return;
                    }
                    let Some(gcx) = weak.upgrade() else {
                        return;
                    };
                    for key in std::mem::take(&mut published).into_keys() {
                        gcx.event_bus.invalidate(Partition::Project, key, GapReason::EpochChanged);
                    }
                    generation += 1;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, ControlRequest, DataEnvelope, DataType, Identity, Interest,
        TopicError, WireRecord,
    };
    use serde_json::json;

    use crate::event_bus_core::hub::{Connection, Principal};

    static PROBE: ChangeSignal = ChangeSignal::new();
    static COMPUTES: AtomicUsize = AtomicUsize::new(0);
    static SOURCE: AtomicU64 = AtomicU64::new(0);

    fn probe(gcx: &GlobalContext, name: &str) -> TopicKey {
        scoped_key(gcx, Topic::WorkspaceFiles, None, None, Some(name))
    }

    async fn connect(gcx: &GlobalContext, name: &str, keys: &[&TopicKey]) -> (Connection, String) {
        let principal = Principal::new(name.into());
        let mut conn = gcx
            .event_bus
            .open(
                principal.clone(),
                Identity::Worker {
                    instance_id: "worker".into(),
                    project_id: "local".into(),
                },
            )
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = conn.next().await
        else {
            panic!("hello first");
        };
        let request = ControlRequest {
            connection_id: hello.connection_id.clone(),
            request_id: 1,
            replace: Some(
                keys.iter()
                    .map(|key| Interest {
                        topic: key.topic,
                        scope: key.scope.clone(),
                        cursor: None,
                        credits: None,
                    })
                    .collect(),
            ),
            reset: None,
        };
        gcx.event_bus
            .commit_with_fresh_snapshots(
                &principal,
                request,
                |_| Ok(Partition::Project),
                |key| variant(key).is_some(),
            )
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::SubscriptionAck(_),
            ..
        })) = conn.next().await
        else {
            panic!("ack second");
        };
        (conn, hello.connection_id)
    }

    async fn snapshot(conn: &mut Connection) -> DataEnvelope {
        loop {
            match conn.next().await {
                Some(WireRecord::Data(frame)) if frame.data_type == DataType::Snapshot => {
                    return frame
                }
                Some(WireRecord::Data(frame)) if frame.data_type == DataType::Unavailable => {
                    continue
                }
                Some(WireRecord::Control(ControlEnvelope {
                    record: ControlRecord::Heartbeat(_),
                    ..
                })) => continue,
                other => panic!("expected a snapshot, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn producer_serves_eager_keys_from_cache_and_cuts_object_keys_per_subscriber() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        spawn_producer(
            &gcx,
            Producer {
                owns: |key| {
                    key.topic == Topic::WorkspaceFiles
                        && variant(key).is_none_or(|name| name.starts_with("probe"))
                },
                eager: |gcx| vec![scoped_key(gcx, Topic::WorkspaceFiles, None, None, None)],
                coalesce: Duration::from_millis(5),
                changes: PROBE.subscribe(),
                compute: Arc::new(|_gcx, key| {
                    Box::pin(async move {
                        COMPUTES.fetch_add(1, Ordering::SeqCst);
                        Projection::Snapshot(json!({
                            "key": variant(&key),
                            "source": SOURCE.load(Ordering::SeqCst),
                        }))
                    })
                }),
            },
        );
        let eager = scoped_key(&gcx, Topic::WorkspaceFiles, None, None, None);
        let lazy = probe(&gcx, "probe-lazy");
        let (mut first, _) = connect(&gcx, "first", &[&eager, &lazy]).await;
        let mut seen = vec![snapshot(&mut first).await, snapshot(&mut first).await];
        seen.sort_by_key(|frame| frame.payload["key"].as_str().map(String::from));
        assert_eq!(seen[0].payload, json!({"key": null, "source": 0}));
        assert_eq!(seen[1].payload, json!({"key": "probe-lazy", "source": 0}));
        assert_eq!(COMPUTES.load(Ordering::SeqCst), 2);
        let lazy_seq = seen[1].seq;

        let (mut second, _) = connect(&gcx, "second", &[&eager, &lazy]).await;
        let mut again = vec![snapshot(&mut second).await, snapshot(&mut second).await];
        again.sort_by_key(|frame| frame.payload["key"].as_str().map(String::from));
        assert_eq!(again[0].payload, json!({"key": null, "source": 0}));
        assert_eq!(
            again[1].seq, lazy_seq,
            "an unchanged fresh cut keeps its sequence"
        );
        assert_eq!(
            COMPUTES.load(Ordering::SeqCst),
            3,
            "a new object subscriber gets a fresh cut; the eager project key is served from cache"
        );

        SOURCE.store(7, Ordering::SeqCst);
        PROBE.bump();
        let mut updated = vec![snapshot(&mut first).await, snapshot(&mut first).await];
        updated.sort_by_key(|frame| frame.payload["key"].as_str().map(String::from));
        assert_eq!(updated[0].payload["source"], 7);
        assert_eq!(updated[1].payload["source"], 7);
        let mut seen_second = vec![snapshot(&mut second).await, snapshot(&mut second).await];
        seen_second.sort_by_key(|frame| frame.payload["key"].as_str().map(String::from));
        assert_eq!(seen_second[0].payload["source"], 7);
        assert_eq!(seen_second[1].payload["source"], 7);
        assert_eq!(COMPUTES.load(Ordering::SeqCst), 5);

        drop(first);
        drop(second);
        let mut forgotten = false;
        for _ in 0..1000 {
            if gcx.event_bus.cursor(&Partition::Project, &lazy).is_none() {
                forgotten = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(forgotten, "an uninterested variant key is forgotten");
        assert!(
            gcx.event_bus.cursor(&Partition::Project, &eager).is_some(),
            "eager keys stay cached without interest"
        );
        assert_eq!(COMPUTES.load(Ordering::SeqCst), 5);
    }

    #[derive(Debug, PartialEq, Serialize, serde::Deserialize)]
    struct Params {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        staged: Option<bool>,
    }

    #[test]
    fn variants_round_trip_and_reject_non_canonical_spellings() {
        let params = Params {
            path: "src/main.rs".into(),
            staged: Some(true),
        };
        let encoded = encode_variant("diff", &params).unwrap();
        assert!(encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_eq!(decode_variant::<Params>(&encoded, "diff"), Some(params));
        assert_eq!(decode_variant::<Params>(&encoded, "tree"), None);
        let spaced = format!(
            "diff-{}",
            URL_SAFE_NO_PAD.encode(br#"{ "path": "src/main.rs", "staged": true }"#)
        );
        assert_eq!(decode_variant::<Params>(&spaced, "diff"), None);
        let reordered = format!(
            "diff-{}",
            URL_SAFE_NO_PAD.encode(br#"{"staged":true,"path":"src/main.rs"}"#)
        );
        assert_eq!(decode_variant::<Params>(&reordered, "diff"), None);
        let long = Params {
            path: "x".repeat(MAX_VARIANT_BYTES),
            staged: None,
        };
        assert_eq!(encode_variant("diff", &long), None);
    }

    #[tokio::test]
    async fn revoked_keys_purge_cached_data_without_closing_the_connection() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let (source, changes) = watch::channel(0_u64);
        let state = changes.clone();
        spawn_producer(
            &gcx,
            Producer {
                owns: |key| {
                    key.topic == Topic::WorkspaceGit
                        && variant(key).is_some_and(|name| name.starts_with("gate"))
                },
                eager: |_| Vec::new(),
                coalesce: Duration::from_millis(5),
                changes,
                compute: Arc::new(move |_gcx, key| {
                    let phase = *state.borrow();
                    Box::pin(async move {
                        if variant(&key) == Some("gate-a") {
                            match phase {
                                0 => {
                                    Projection::Snapshot(json!({"secret": "visible while allowed"}))
                                }
                                1 => Projection::Revoked,
                                _ => Projection::Snapshot(json!({"secret": "freshly authorized"})),
                            }
                        } else {
                            Projection::Snapshot(json!({"sibling": u64::from(phase == 2)}))
                        }
                    })
                }),
            },
        );
        let gated = scoped_key(&gcx, Topic::WorkspaceGit, None, None, Some("gate-a"));
        let other = scoped_key(&gcx, Topic::WorkspaceGit, None, None, Some("gate-b"));
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut conn, connection_id) = connect(&gcx, "viewer", &[&gated, &other]).await;
            let mut initial = [snapshot(&mut conn).await, snapshot(&mut conn).await];
            initial.sort_by(|a, b| a.scope.cmp(&b.scope));
            let [initial_gated, initial_sibling] = initial;
            assert_eq!(initial_gated.scope, gated.scope);
            assert_eq!(initial_gated.payload["secret"], "visible while allowed");
            assert_eq!(initial_sibling.scope, other.scope);
            assert_eq!(initial_sibling.payload, json!({"sibling": 0}));

            source.send_replace(1);
            assert_eq!(
                conn.next().await,
                Some(WireRecord::Control(ControlEnvelope::new(
                    ControlRecord::TopicError(TopicError {
                        topic: gated.topic,
                        scope: gated.scope.clone(),
                        code: ErrorCode::Revoked,
                        request_id: None,
                    }),
                )))
            );
            assert!(gcx.event_bus.cursor(&Partition::Project, &gated).is_none());
            assert_eq!(
                gcx.event_bus.interests(),
                vec![(Partition::Project, other.clone())],
                "terminal revoke must remove only the exact key's membership"
            );

            source.send_replace(2);
            let Some(WireRecord::Data(update)) = conn.next().await else {
                panic!("sibling must keep streaming on the same connection");
            };
            assert_eq!(update.topic, other.topic);
            assert_eq!(update.scope, other.scope, "no data for the revoked key");
            assert_eq!(update.data_type, DataType::Snapshot);
            assert_eq!(update.payload, json!({"sibling": 1}));
            assert_eq!(update.epoch, initial_sibling.epoch);
            assert!(update.seq > initial_sibling.seq);
            assert!(gcx.event_bus.cursor(&Partition::Project, &gated).is_none());

            let request = ControlRequest {
                connection_id,
                request_id: 2,
                replace: Some(vec![
                    Interest {
                        topic: gated.topic,
                        scope: gated.scope.clone(),
                        cursor: Some(Cursor {
                            epoch: initial_gated.epoch.clone(),
                            seq: initial_gated.seq,
                        }),
                        credits: None,
                    },
                    Interest {
                        topic: other.topic,
                        scope: other.scope.clone(),
                        cursor: None,
                        credits: None,
                    },
                ]),
                reset: None,
            };
            let ack = gcx
                .event_bus
                .commit_with_fresh_snapshots(
                    &Principal::new("viewer".into()),
                    request,
                    |key| {
                        (key == &gated || key == &other)
                            .then_some(Partition::Project)
                            .ok_or(ErrorCode::Unauthorized)
                    },
                    |key| variant(key).is_some(),
                )
                .unwrap();
            assert_eq!(ack.request_id, 2);
            assert_eq!(
                conn.next().await,
                Some(WireRecord::Control(ControlEnvelope::new(
                    ControlRecord::SubscriptionAck(ack),
                )))
            );
            let Some(WireRecord::Data(fresh)) = conn.next().await else {
                panic!("authorized re-add must yield a fresh snapshot");
            };
            assert_eq!(fresh.topic, gated.topic);
            assert_eq!(fresh.scope, gated.scope);
            assert_eq!(fresh.data_type, DataType::Snapshot);
            assert_eq!(fresh.subscription_revision, ack.subscription_revision);
            assert_eq!(fresh.payload, json!({"secret": "freshly authorized"}));
            assert_ne!(fresh.epoch, initial_gated.epoch);
        })
        .await
        .expect("keyed revocation and authorized re-add complete");
    }

    #[derive(Serialize)]
    struct Search {
        q: String,
        limit: u32,
    }

    #[test]
    fn variants_match_the_gui_encoder_byte_for_byte() {
        let diff = Params {
            path: "src/main.rs".into(),
            staged: Some(true),
        };
        assert_eq!(
            encode_variant("diff", &diff).unwrap(),
            "diff-eyJwYXRoIjoic3JjL21haW4ucnMiLCJzdGFnZWQiOnRydWV9"
        );
        let search = Search {
            q: "ünïcode ✓ \"quoted\"\n".into(),
            limit: 5,
        };
        assert_eq!(
            encode_variant("search", &search).unwrap(),
            "search-eyJxIjoiw7xuw69jb2RlIOKckyBcInF1b3RlZFwiXG4iLCJsaW1pdCI6NX0"
        );
    }
}
