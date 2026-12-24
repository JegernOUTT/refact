//! Requests of Air's own.

use agent_client_protocol::v1::schema::{ContentBlock, Meta, SessionId as WireId};
use agent_client_protocol::v1::Responder;
use agent_client_protocol::{Error, JsonRpcMessage, JsonRpcRequest, UntypedMessage};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::super::parse::{self, invalid, session_id};
use super::super::{respond, run, wire_error, Connection, Server};
use super::index;
use super::show::task_of;
use crate::core::{GoalChange, Steered};
use crate::features::Features;

pub(super) const GOAL: &str = "_session/goal";
const STEERING: &str = "_session/steering";
const FENCE: &str = "_session/delivery_fence";
const STOP_TASK: &str = "_session/async_task/stop";

/// One of them, not looked at yet.
#[derive(Clone, Debug)]
pub(in crate::v1) struct Request {
    method: String,
    params: Value,
}

impl JsonRpcMessage for Request {
    fn matches_method(method: &str) -> bool {
        matches!(method, GOAL | STEERING | FENCE | STOP_TASK) || is_of_index(method)
    }

    fn method(&self) -> &str {
        &self.method
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, Error> {
        UntypedMessage::new(&self.method, &self.params)
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self, Error> {
        Ok(Self {
            method: method.to_owned(),
            params: params.clone(),
        })
    }
}

impl JsonRpcRequest for Request {
    type Response = Value;
}

fn is_of_index(method: &str) -> bool {
    use index::{ARCHIVE, BATCH_GET, RENAME, SUBSCRIBE, UNARCHIVE, UNSUBSCRIBE};
    matches!(
        method,
        RENAME | ARCHIVE | UNARCHIVE | BATCH_GET | SUBSCRIBE | UNSUBSCRIBE
    )
}

impl Request {
    fn is_offered(&self, features: &Features) -> bool {
        match is_of_index(&self.method) {
            true => index::is_offered(features),
            false => features.is_air(),
        }
    }

    pub(super) fn read<T: DeserializeOwned>(self) -> Result<T, Error> {
        serde_json::from_value(self.params).map_err(|error| invalid(error.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoalRequest {
    session_id: WireId,
    #[serde(flatten)]
    action: GoalAction,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum GoalAction {
    Set { objective: String },
    Pause,
    Resume,
    Clear,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SteeringRequest {
    session_id: WireId,
    prompt: Vec<ContentBlock>,
    #[serde(rename = "_meta")]
    meta: Option<SteeringMeta>,
}

#[derive(Deserialize)]
struct SteeringMeta {
    steering: Option<Steering>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Steering {
    idle_behavior: Option<IdleBehavior>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum IdleBehavior {
    /// Without a turn, Air wants the message back and sends it as a prompt.
    PromptRequired,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fence {
    session_id: WireId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopTask {
    session_id: WireId,
    async_task_id: String,
}

/// The message at which Air wants to fork the session.
pub(in crate::v1) fn fork_point(meta: Option<&Meta>) -> Option<String> {
    let fork = meta?.get("jetbrains")?.get("air")?.get("fork")?;
    let id = fork.get("messageId")?.as_str()?;
    // Air splits long messages.
    let id = match id.rsplit_once(":segment:") {
        Some((id, number)) if number.bytes().all(|byte| byte.is_ascii_digit()) => id,
        _ => id,
    };
    (fork.get("version") == Some(&json!(1)) && !id.trim().is_empty()).then(|| id.to_owned())
}

impl Server {
    pub(in crate::v1) fn air_request(
        &self,
        request: Request,
        responder: Responder<Value>,
        connection: &Connection,
    ) {
        let offered = self.core().and_then(|core| {
            let offered = request.is_offered(core.features());
            offered.then_some(()).ok_or_else(Error::method_not_found)
        });
        if let Err(error) = offered {
            return respond(responder, Err(error));
        }
        match request.method.as_str() {
            GOAL => self.change_goal(request, responder, connection),
            STEERING => self.steer(request, responder, connection),
            FENCE => self.fence(request, responder, connection),
            STOP_TASK => self.stop_task(request, responder, connection),
            index::RENAME => self.rename(request, responder, connection),
            index::ARCHIVE => self.archive(request, true, responder, connection),
            index::UNARCHIVE => self.archive(request, false, responder, connection),
            index::BATCH_GET => self.batch_get(request, responder, connection),
            index::SUBSCRIBE => self.subscribe(request, responder, connection),
            index::UNSUBSCRIBE => self.unsubscribe(request, responder),
            _ => respond(responder, Err(Error::method_not_found())),
        }
    }

    /// Reaches the session before the next message of the client is read, like a setting.
    fn change_goal(&self, request: Request, responder: Responder<Value>, connection: &Connection) {
        self.answer(responder, connection, |core| {
            let changed = request.read::<GoalRequest>().and_then(|request| {
                let id = session_id(&request.session_id)?;
                let change = match request.action {
                    GoalAction::Set {
                        objective,
                    } if objective.trim().is_empty() => {
                        return Err(invalid("a goal needs an objective"));
                    }
                    GoalAction::Set {
                        objective,
                    } => GoalChange::Set(objective),
                    GoalAction::Pause => GoalChange::Pause,
                    GoalAction::Resume => GoalChange::Resume,
                    GoalAction::Clear => GoalChange::Clear,
                };
                Ok(core.change_goal(&id, change))
            });
            async move {
                changed?.await.map_err(wire_error)?;
                Ok(json!({}))
            }
        });
    }

    /// Of a session that Refact does not know, nothing is on its way.
    fn fence(&self, request: Request, responder: Responder<Value>, connection: &Connection) {
        self.answer(responder, connection, |core| {
            let request = request.read::<Fence>();
            let id = request.and_then(|request| session_id(&request.session_id));
            let told = id.map(|id| core.fence(&id));
            async move {
                if let Ok(told) = told {
                    told.await;
                }
                Ok(json!({}))
            }
        });
    }

    fn stop_task(&self, request: Request, responder: Responder<Value>, connection: &Connection) {
        self.answer(responder, connection, |core| async move {
            let request: StopTask = request.read()?;
            let id = session_id(&request.session_id)?;
            let task = task_of(&request.async_task_id);
            let stopped = core.stop_task(&id, task).await;
            Ok(json!({"stopped": stopped.map_err(wire_error)?}))
        });
    }

    /// Reaches the session before the next message of the client is read, like a prompt.
    fn steer(&self, request: Request, responder: Responder<Value>, connection: &Connection) {
        let sent = self.core().and_then(|core| {
            let request: SteeringRequest = request.read()?;
            let id = session_id(&request.session_id)?;
            let blocks = parse::blocks(request.prompt)?;
            let steering = request.meta.and_then(|meta| meta.steering);
            let idle = steering.and_then(|steering| steering.idle_behavior);
            Ok(core.steer(&id, blocks, idle.is_none()))
        });
        match sent {
            Ok(answer) => run(connection, async move {
                let answer = answer.await.map_err(wire_error);
                let outcome = answer.map(|steered| match steered {
                    Steered::Injected => json!({"outcome": "injected"}),
                    Steered::Started => json!({"outcome": "startedNewTurn"}),
                    Steered::NoTurn => {
                        json!({"outcome": "promptRequired", "reason": "noRunningTurn"})
                    }
                });
                respond(responder, outcome);
            }),
            Err(error) => respond(responder, Err(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fork_point_names_the_message_without_its_segment() {
        let point = |fork: Value| {
            let meta = json!({"jetbrains": {"air": {"fork": fork}}});
            fork_point(meta.as_object())
        };
        let id = |id: &str| json!({"version": 1, "messageId": id});
        assert_eq!(point(id("m1")).as_deref(), Some("m1"));
        assert_eq!(point(id("m1:segment:12")).as_deref(), Some("m1"));
        assert_eq!(point(id("m1:segment:x")).as_deref(), Some("m1:segment:x"));
        assert_eq!(point(id(" ")), None);
        assert_eq!(point(json!({"version": 2, "messageId": "m1"})), None);
        assert_eq!(fork_point(None), None);
    }
}
