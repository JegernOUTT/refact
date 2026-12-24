//! Air's index of sessions: more about each, changes as they happen, and the archive.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use agent_client_protocol::v1::schema::{Meta, SessionId as WireId};
use agent_client_protocol::v1::Responder;
use agent_client_protocol::{Error, UntypedMessage};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use super::super::parse::{invalid, session_id};
use super::super::{render, respond, run, wire_error, Connection, Server};
use super::requests::Request;
use super::Record;
use crate::core::{ArchiveFilter, ListChange, ListQuery, RowState, SessionRow, Transcript};
use crate::features::Features;
use crate::update::Role;

pub(super) const RENAME: &str = "_session/rename";
pub(super) const ARCHIVE: &str = "_session/archive";
pub(super) const UNARCHIVE: &str = "_session/unarchive";
pub(super) const BATCH_GET: &str = "_session/batch_get";
pub(super) const SUBSCRIBE: &str = "_session/list/subscribe";
pub(super) const UNSUBSCRIBE: &str = "_session/list/unsubscribe";
const CHANGES: &str = "_session/list/changes";

pub(super) const CAPABILITIES: [&str; 6] = [
    "sessionIndex",
    "sessionBatchGet",
    "sessionArchive",
    "sessionRename",
    "sessionListSubscribe",
    "sessionWorktrees",
];

const MAX_PAGE: u64 = 100;
const MAX_SUBSCRIPTIONS: usize = 128;

pub(in crate::v1) fn is_offered(features: &Features) -> bool {
    features.air_has("sessionIndex")
}

/// Search in the text of sessions.
pub(super) const TRANSCRIPT_TEXT: &str = "sessionTranscriptText";

pub(super) fn has_text(features: &Features) -> bool {
    is_offered(features) && features.air_has(TRANSCRIPT_TEXT)
}

/// An Air without the index deletes a session that is done, and can open it again.
pub(in crate::v1) fn archives_deleted(features: &Features) -> bool {
    features.is_air() && !is_offered(features)
}

/// The lists that Air follows, by the id it got for each. Dropping one ends it.
#[derive(Default)]
pub(in crate::v1) struct Subscriptions(Mutex<HashMap<String, DropGuard>>);

impl Subscriptions {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, DropGuard>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filter {
    limit: Option<u64>,
    archived: Option<Archived>,
    include_worktrees: Option<bool>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Archived {
    Unarchived,
    Archived,
    All,
}

/// What Air's `session/list` asks for beyond the standard.
pub(in crate::v1) fn refine(
    query: &mut ListQuery,
    meta: Option<&Meta>,
    features: &Features,
) -> Result<(), Error> {
    let list = meta
        .filter(|_| is_offered(features))
        .and_then(|meta| meta.get("jetbrains")?.get("air")?.get("list"));
    let Some(list) = list.filter(|list| !list.is_null()) else {
        return Ok(());
    };
    let filter = Filter::deserialize(list).map_err(|error| invalid(error.to_string()))?;
    if filter.limit == Some(0) {
        return Err(invalid("limit must be at least 1"));
    }
    query.limit = filter.limit.map(|limit| limit.min(MAX_PAGE) as usize);
    query.worktrees = filter.include_worktrees.unwrap_or(false);
    query.archived = match filter.archived {
        None | Some(Archived::Unarchived) => ArchiveFilter::Unarchived,
        Some(Archived::Archived) => ArchiveFilter::Archived,
        Some(Archived::All) => ArchiveFilter::All,
    };
    Ok(())
}

pub(in crate::v1) fn row(row: &SessionRow, features: &Features) -> Option<Meta> {
    if !is_offered(features) {
        return None;
    }
    let mut air = Record::default();
    air.set("archived", row.archived);
    air.set(
        "state",
        match row.state {
            RowState::Idle => "idle",
            RowState::Running => "running",
            RowState::RequiresAction => "requires_action",
            RowState::Error => "error",
        },
    );
    if let Some(model) = &row.model {
        air.set("model", model.as_str());
    }
    if let Some(source) = &row.forked_from {
        air.set("forkedFrom", source.to_string());
    }
    if row.own_worktree {
        air.set("agentWorktree", true);
    }
    if let Some(amount) = row.cost_usd.filter(|amount| *amount > 0.0) {
        air.set("cost", json!({"amount": amount, "currency": "USD"}));
    }
    air.meta()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Named {
    session_id: WireId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rename {
    session_id: WireId,
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BatchGet {
    session_ids: Vec<WireId>,
    #[serde(rename = "_meta")]
    meta: Option<Value>,
}

impl BatchGet {
    /// Whether the text of the only session is asked for, or just its revision, and where it works.
    fn transcript(&self) -> Result<Option<(PathBuf, bool)>, Error> {
        let air = self
            .meta
            .as_ref()
            .and_then(|meta| meta.pointer("/jetbrains/air"));
        let Some(include) = air.and_then(|air| air.get("include")) else {
            return Ok(None);
        };
        let with_text = match include.as_str() {
            Some("transcriptRevision") => Some(false),
            Some("transcriptTextSnapshot") => Some(true),
            _ => None,
        };
        let cwd = air.and_then(|air| air.get("cwd")?.as_str());
        let cwd = cwd.map(PathBuf::from).filter(|cwd| cwd.is_absolute());
        match (with_text, cwd, self.session_ids.len()) {
            (Some(with_text), Some(cwd), 1) => Ok(Some((cwd, with_text))),
            _ => Err(invalid(
                "Transcript text needs one session id, an absolute cwd and a known include",
            )),
        }
    }
}

#[derive(Deserialize)]
struct Subscribe {
    cwd: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Unsubscribe {
    subscription_id: String,
}

fn wire_rows(rows: Vec<SessionRow>, features: &Features) -> Value {
    rows.into_iter()
        .map(|row| json!(render::row(row, features)))
        .collect()
}

fn wire_transcript(transcript: Transcript) -> Value {
    let mut wire = json!({"revision": transcript.revision});
    if let Some(said) = transcript.said {
        let message = |(role, text)| {
            let role = if role == Role::User {
                "user"
            } else {
                "assistant"
            };
            json!({"role": role, "text": text})
        };
        wire["messages"] = said.messages.into_iter().map(message).collect();
        wire["truncated"] = json!(said.truncated);
    }
    wire
}

impl Server {
    pub(super) fn rename(
        &self,
        request: Request,
        responder: Responder<Value>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| async move {
            let request: Rename = request.read()?;
            let id = session_id(&request.session_id)?;
            core.rename(&id, &request.title).await.map_err(wire_error)?;
            Ok(json!({}))
        });
    }

    pub(super) fn archive(
        &self,
        request: Request,
        archived: bool,
        responder: Responder<Value>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| async move {
            let request: Named = request.read()?;
            let id = session_id(&request.session_id)?;
            core.set_archived(&id, archived).await.map_err(wire_error)?;
            Ok(json!({}))
        });
    }

    pub(super) fn batch_get(
        &self,
        request: Request,
        responder: Responder<Value>,
        connection: &Connection,
    ) {
        self.answer(responder, connection, |core| async move {
            let request = request.read::<BatchGet>()?;
            let transcript = request.transcript()?;
            let ids = request.session_ids;
            let mut seen = HashSet::new();
            if !ids
                .iter()
                .all(|id| !id.0.trim().is_empty() && seen.insert(id))
            {
                return Err(invalid("sessionIds must be distinct and not blank"));
            }
            // An id that is not Refact's names nothing that Refact has.
            let ids: Vec<_> = ids.iter().filter_map(|id| session_id(id).ok()).collect();
            let features = core.features();
            let Some((cwd, with_text)) = transcript else {
                let rows = core.find_rows(&ids).await.map_err(wire_error)?;
                return Ok(json!({"sessions": wire_rows(rows, features)}));
            };
            if !has_text(features) {
                return Err(invalid("Declare sessionTranscriptText in initialize first"));
            }
            let found = match ids.first() {
                Some(id) => core.transcript(id, &cwd, with_text).await,
                None => Ok(None),
            };
            let Some((row, transcript)) = found.map_err(wire_error)? else {
                return Ok(json!({"sessions": []}));
            };
            let mut rows = wire_rows(vec![row], features);
            let snapshot = wire_transcript(transcript);
            rows[0]["_meta"]["jetbrains"]["air"]["transcriptTextSnapshot"] = snapshot;
            Ok(json!({"sessions": rows}))
        });
    }

    pub(super) fn subscribe(
        &self,
        request: Request,
        responder: Responder<Value>,
        connection: &Connection,
    ) {
        let subscribed = self.core().and_then(|core| {
            let cwd = request.read::<Subscribe>()?.cwd;
            if !cwd.is_absolute() {
                return Err(invalid("cwd must be an absolute path"));
            }
            let mut subscriptions = self.subscriptions().lock();
            if subscriptions.len() >= MAX_SUBSCRIPTIONS {
                return Err(invalid("Too many lists are followed already")
                    .data(json!({"reason": "too_many_subscriptions"})));
            }
            let id = Uuid::new_v4().to_string();
            let ended = CancellationToken::new();
            subscriptions.insert(id.clone(), ended.clone().drop_guard());
            Ok((id, ended, core.watch(cwd), core.features().clone()))
        });
        let (id, ended, mut changes, features) = match subscribed {
            Ok(subscribed) => subscribed,
            Err(error) => return respond(responder, Err(error)),
        };
        // No change may arrive before Air knows the id.
        respond(responder, Ok(json!({"subscriptionId": id})));
        let to = connection.clone();
        run(connection, async move {
            loop {
                let change = tokio::select! {
                    biased;
                    () = ended.cancelled() => return,
                    change = changes.next() => change,
                };
                let Some(ListChange {
                    changed,
                    removed,
                }) = change
                else {
                    return;
                };
                let removed: Vec<_> = removed.iter().map(ToString::to_string).collect();
                let params = json!({
                    "subscriptionId": id,
                    "sessions": wire_rows(changed, &features),
                    "removed": removed,
                });
                let told = UntypedMessage::new(CHANGES, params)
                    .and_then(|notification| to.send_notification(notification));
                if let Err(error) = told {
                    tracing::debug!(%error, "the client is gone");
                    return;
                }
            }
        });
    }

    /// Ending a subscription that does not exist succeeds.
    pub(super) fn unsubscribe(&self, request: Request, responder: Responder<Value>) {
        let ended = request.read::<Unsubscribe>().map(|request| {
            self.subscriptions().lock().remove(&request.subscription_id);
            json!({})
        });
        respond(responder, ended);
    }
}
