use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use refact_runtime_api::event_bus::TopicKey;
use crate::event_bus_core::{
    hub::{Hub, Partition},
    signals::apps::{CHANGE, MEMBERSHIP},
};
use uuid::Uuid;
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_VIEWS: usize = 128;
const MAX_PENDING: usize = 16;
#[derive(Clone, Debug, Serialize)]
pub struct EventEnvelope {
    pub generation: Uuid,
    pub seq: u64,
    pub kind: String,
    pub data: Value,
    #[serde(skip)]
    pub(crate) source_view_stamp: Option<refact_scheduler_core::sources::SourceViewStamp>,
}
struct Events {
    seq: u64,
    ring: VecDeque<EventEnvelope>,
}
pub struct EventJournal {
    generation: Uuid,
    events: Mutex<Events>,
}
impl EventJournal {
    pub fn new() -> Self {
        Self {
            generation: Uuid::new_v4(),
            events: Mutex::new(Events {
                seq: 0,
                ring: VecDeque::new(),
            }),
        }
    }
    pub fn watermark(&self) -> u64 {
        self.events.lock().unwrap().seq
    }
    pub fn snapshot(&self) -> Vec<EventEnvelope> {
        self.events.lock().unwrap().ring.iter().cloned().collect()
    }
    pub fn emit(&self, kind: &str, data: Value) -> EventEnvelope {
        self.push(kind, data, None)
    }
    pub(super) fn emit_source(&self, event: refact_scheduler_core::sources::SourceEvent) {
        let stamp = event.view_stamp();
        self.push(
            "source",
            serde_json::to_value(event).unwrap_or_default(),
            stamp,
        );
    }
    fn push(
        &self,
        kind: &str,
        data: Value,
        source_view_stamp: Option<refact_scheduler_core::sources::SourceViewStamp>,
    ) -> EventEnvelope {
        let mut events = self.events.lock().unwrap();
        events.seq += 1;
        let event = EventEnvelope {
            generation: self.generation,
            seq: events.seq,
            kind: kind.into(),
            data,
            source_view_stamp,
        };
        if events.ring.len() >= 256 {
            events.ring.pop_front();
        }
        events.ring.push_back(event.clone());
        drop(events);
        CHANGE.bump();
        event
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct ViewPresence {
    pub visible: Option<bool>,
    pub focused: Option<bool>,
    pub ready: Option<bool>,
}
#[derive(Clone)]
pub struct View {
    pub app_id: Uuid,
    pub chat_id: Option<String>,
    pub binding_id: Option<Uuid>,
    pub revision: String,
    pub generation: Uuid,
    pub visible: bool,
    pub focused: bool,
    pub ready: bool,
    token: String,
    pub key: TopicKey,
    pub source_ids: Vec<String>,
    pub(super) resource_grants: HashMap<String, refact_scheduler_core::sources::SourceViewStamp>,
    pub events_after: u64,
    hub: Weak<Hub>,
}
impl View {
    pub fn live(&self) -> bool {
        self.hub.upgrade().is_some_and(|hub| {
            hub.interests()
                .contains(&(Partition::Project, self.key.clone()))
        })
    }
}
pub struct Pending {
    pub view_id: Uuid,
    pub generation: Uuid,
    pub tx: oneshot::Sender<Value>,
    pub expires: Instant,
}
#[derive(Default)]
pub struct Views {
    entries: HashMap<Uuid, View>,
    pending: HashMap<Uuid, Pending>,
}
impl Views {
    pub fn list(&mut self, chat_id: Option<&str>) -> Value {
        self.prune();
        Self::rows(
            self.entries
                .iter()
                .filter(|(_, v)| chat_id.is_none_or(|id| v.chat_id.as_deref() == Some(id))),
        )
    }
    pub(crate) fn projection_candidates(
        &self,
        key: &TopicKey,
        view_id: Option<Uuid>,
    ) -> impl Iterator<Item = (&Uuid, &View)> {
        let key = key.clone();
        self.entries.iter().filter(move |(id, v)| match view_id {
            Some(wanted) => **id == wanted && v.key == key,
            None => {
                crate::event_bus_core::keyed::chat_id(&v.key)
                    == crate::event_bus_core::keyed::chat_id(&key)
            }
        })
    }
    pub(crate) fn rows<'a>(rows: impl Iterator<Item = (&'a Uuid, &'a View)>) -> Value {
        let mut rows: Vec<_> = rows.collect();
        rows.sort_by_key(|(id, v)| (!v.ready, !v.focused, !v.visible, **id));
        json!(rows.into_iter().map(|(id,v)| json!({
            "view_id":id,"app_id":v.app_id,"chat_id":v.chat_id,"binding_id":v.binding_id,
            "revision":v.revision,"generation":v.generation,"visible":v.visible,"focused":v.focused,
            "ready":v.ready,"stale":false,"usable":v.ready,
        })).collect::<Vec<_>>())
    }
    pub fn active(&mut self) -> Vec<(Uuid, View)> {
        self.prune();
        self.entries
            .iter()
            .map(|(id, v)| (*id, v.clone()))
            .collect()
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.pending.clear();
    }
    fn prune(&mut self) {
        let now = Instant::now();
        let before = self.entries.len();
        self.entries.retain(|_, v| v.live());
        if self.entries.len() != before {
            MEMBERSHIP.bump();
            CHANGE.bump();
        }
        self.pending
            .retain(|_, p| p.expires > now && self.entries.contains_key(&p.view_id));
    }
    pub fn register(
        &mut self,
        view_id: Uuid,
        app_id: Uuid,
        chat_id: Option<String>,
        binding_id: Option<Uuid>,
        revision: String,
        key: TopicKey,
        source_ids: Vec<String>,
        events_after: u64,
        hub: &Arc<Hub>,
    ) -> Result<Value, String> {
        self.prune();
        if !hub.interests().contains(&(Partition::Project, key.clone())) {
            return Err("app view requires an active event bus interest".into());
        }
        if self.entries.contains_key(&view_id) {
            return Err("view is already registered".into());
        }
        if self.entries.len() >= MAX_VIEWS {
            return Err("view capacity reached".into());
        }
        let generation = Uuid::new_v4();
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        self.entries.insert(
            view_id,
            View {
                app_id,
                chat_id,
                binding_id,
                revision: revision.clone(),
                generation,
                visible: false,
                focused: false,
                ready: false,
                token: token.clone(),
                key,
                source_ids,
                resource_grants: HashMap::new(),
                events_after,
                hub: Arc::downgrade(hub),
            },
        );
        MEMBERSHIP.bump();
        CHANGE.bump();
        Ok(
            json!({ "view_id":view_id,"view_token":token,"generation":generation,"revision":revision }),
        )
    }
    pub fn check(&mut self, id: Uuid, token: Option<&str>) -> Result<View, String> {
        self.prune();
        let view = self.entries.get(&id).ok_or("view expired or unavailable")?;
        if !token.is_some_and(|t| crate::host::auth_tokens::token_matches(t, &view.token)) {
            return Err("invalid view credential".into());
        }
        Ok(view.clone())
    }
    pub(super) fn review_resource(
        &mut self,
        id: Uuid,
        generation: Uuid,
        name: String,
        stamp: Option<refact_scheduler_core::sources::SourceViewStamp>,
    ) -> Result<(), String> {
        self.prune();
        let view = self
            .entries
            .get_mut(&id)
            .filter(|v| v.generation == generation)
            .ok_or(super::VIEW_DENIED)?;
        if let Some(stamp) = stamp {
            view.resource_grants.insert(name, stamp);
        } else {
            view.resource_grants.remove(&name);
        }
        Ok(())
    }
    pub fn presence(
        &mut self,
        id: Uuid,
        token: Option<&str>,
        presence: ViewPresence,
    ) -> Result<View, String> {
        self.check(id, token)?;
        let view = self
            .entries
            .get_mut(&id)
            .ok_or("view expired or unavailable")?;
        if let Some(visible) = presence.visible {
            view.visible = visible;
        }
        if let Some(focused) = presence.focused {
            view.focused = focused;
        }
        if let Some(ready) = presence.ready {
            view.ready = ready;
        }
        CHANGE.bump();
        Ok(view.clone())
    }
    pub fn lookup(&mut self, id: Uuid) -> Result<View, String> {
        self.prune();
        self.entries
            .get(&id)
            .cloned()
            .ok_or("view expired or unavailable".into())
    }
    pub(crate) fn remove_generation_without_signal(
        &mut self,
        key: &TopicKey,
        id: Uuid,
        generation: Uuid,
    ) -> bool {
        if !self
            .entries
            .get(&id)
            .is_some_and(|view| view.key == *key && view.generation == generation)
        {
            return false;
        }
        self.entries.remove(&id);
        self.pending.retain(|_, p| p.view_id != id);
        true
    }
    pub fn remove(&mut self, id: Uuid) {
        if self.entries.remove(&id).is_some() {
            MEMBERSHIP.bump();
            CHANGE.bump();
        }
        self.pending.retain(|_, p| p.view_id != id);
    }
    pub fn invalidate(&mut self, app_id: Uuid) {
        self.entries.retain(|_, v| v.app_id != app_id);
        MEMBERSHIP.bump();
        CHANGE.bump();
        self.prune();
    }
    pub fn request(
        &mut self,
        view_id: Uuid,
        view: &View,
    ) -> Result<(Uuid, oneshot::Receiver<Value>), String> {
        self.prune();
        let current = self
            .entries
            .get(&view_id)
            .ok_or("view expired or unavailable")?;
        if current.generation != view.generation {
            return Err("view generation changed".into());
        }
        if self.pending.len() >= MAX_PENDING {
            return Err("capture capacity reached".into());
        }
        let request_id = Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        self.pending.insert(
            request_id,
            Pending {
                view_id,
                generation: view.generation,
                tx,
                expires: Instant::now() + CAPTURE_TIMEOUT,
            },
        );
        Ok((request_id, rx))
    }
    pub fn cancel(&mut self, id: Uuid) {
        self.pending.remove(&id);
    }
    pub fn respond(
        &mut self,
        request_id: Uuid,
        view_id: Uuid,
        view: &View,
        result: Value,
    ) -> Result<(), String> {
        self.prune();
        let pending = self.pending.get(&request_id).ok_or("capture expired")?;
        if pending.view_id != view_id || pending.generation != view.generation {
            return Err("capture view mismatch".into());
        }
        let pending = self.pending.remove(&request_id).unwrap();
        pending
            .tx
            .send(result)
            .map_err(|_| "capture requester disconnected".into())
    }
    pub fn reject(
        &mut self,
        request_id: Uuid,
        view_id: Uuid,
        view: &View,
        error: &str,
    ) -> Result<(), String> {
        let error: String = error.chars().take(200).collect();
        self.respond(
            request_id,
            view_id,
            view,
            json!({"status": "error", "error": error}),
        )
    }
}
