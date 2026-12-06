use std::time::Duration;

use eventsource_stream::{Event, EventStreamError, Eventsource};
use futures::{stream::BoxStream, StreamExt};
use refact_runtime_api::event_bus::{
    ControlRecord, ControlRequest, DataType, Hello, Interest, Scope, SubscriptionAck, Topic,
    TopicKey, WireRecord,
};
use serde_json::Value;

type SseStream = BoxStream<'static, Result<Event, EventStreamError<reqwest::Error>>>;
type BusResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct TestBus {
    pub hello: Hello,
    client: reqwest::Client,
    url: String,
    token: String,
    events: SseStream,
    request_id: u64,
    revision: u64,
    keys: Vec<TopicKey>,
}

async fn next_record(events: &mut SseStream) -> BusResult<WireRecord> {
    let event = events.next().await.ok_or("event bus ended")??;
    Ok(serde_json::from_str(&event.data)?)
}

impl TestBus {
    pub async fn connect(client: &reqwest::Client, url: String, token: &str) -> BusResult<Self> {
        tokio::time::timeout(Duration::from_secs(30), async {
            let response = client
                .get(&url)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .bearer_auth(token)
                .send()
                .await?
                .error_for_status()?;
            if response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                != Some("text/event-stream")
            {
                return Err("event bus response is not text/event-stream".into());
            }
            let mut events = response.bytes_stream().eventsource().boxed();
            let WireRecord::Control(control) = next_record(&mut events).await? else {
                return Err("expected event-bus hello as the first record".into());
            };
            let ControlRecord::Hello(hello) = control.record else {
                return Err("expected event-bus hello as the first record".into());
            };
            if hello.connection_id.is_empty() {
                return Err("event-bus hello is missing its connection ID".into());
            }
            Ok(Self {
                hello,
                client: client.clone(),
                url,
                token: token.into(),
                events,
                request_id: 0,
                revision: 0,
                keys: Vec::new(),
            })
        })
        .await?
    }

    pub async fn replace(&mut self, topics: &[(Topic, Scope)]) -> BusResult<()> {
        self.request_id += 1;
        let replace: Vec<_> = topics
            .iter()
            .map(|(topic, scope)| Interest {
                topic: *topic,
                scope: scope.clone(),
                cursor: None,
                credits: None,
            })
            .collect();
        let keys = replace.iter().map(Interest::key).collect();
        let request = ControlRequest {
            connection_id: self.hello.connection_id.clone(),
            request_id: self.request_id,
            replace: Some(replace),
            reset: None,
        };
        let ack: SubscriptionAck = self
            .client
            .post(format!("{}/control", self.url))
            .bearer_auth(&self.token)
            .json(&request)
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if ack.request_id != self.request_id || ack.subscription_revision <= self.revision {
            return Err(format!("unexpected control response: {ack:?}").into());
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match next_record(&mut self.events).await? {
                    WireRecord::Control(control) => match control.record {
                        ControlRecord::SubscriptionAck(actual) if actual == ack => break,
                        ControlRecord::Heartbeat(_) => {}
                        other => {
                            return Err(format!("expected subscription ACK, got {other:?}").into())
                        }
                    },
                    WireRecord::Data(data) if data.subscription_revision <= self.revision => {}
                    other => return Err(format!("expected subscription ACK, got {other:?}").into()),
                }
            }
            self.revision = ack.subscription_revision;
            self.keys = keys;
            Ok(())
        })
        .await?
    }

    /// Observe the next project event without treating deltas as snapshots.
    pub async fn next_data(&mut self) -> BusResult<refact_runtime_api::event_bus::DataEnvelope> {
        loop {
            match next_record(&mut self.events).await? {
                WireRecord::Control(control) => match control.record {
                    ControlRecord::Heartbeat(_) => {}
                    other => return Err(format!("unexpected event bus control: {other:?}").into()),
                },
                WireRecord::Data(data) if data.subscription_revision < self.revision => {}
                WireRecord::Data(data) => {
                    let key = TopicKey {
                        topic: data.topic,
                        scope: data.scope.clone(),
                    };
                    if data.subscription_revision != self.revision || !self.keys.contains(&key) {
                        return Err(format!("unexpected event bus key or revision: {key:?}").into());
                    }
                    return Ok(data);
                }
            }
        }
    }

    pub async fn next_snapshot(&mut self) -> BusResult<(Topic, Value)> {
        loop {
            let data = self.next_data().await?;
            match data.data_type {
                DataType::Snapshot => return Ok((data.topic, data.payload)),
                // A worker disappears during lifecycle tests; new snapshots follow.
                DataType::Gap | DataType::Unavailable => {}
                other => {
                    return Err(format!(
                        "expected small snapshot for {:?}, got {other:?}",
                        data.topic
                    )
                    .into())
                }
            }
        }
    }
}
