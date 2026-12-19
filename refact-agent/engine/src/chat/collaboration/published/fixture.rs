//! Test support: committed thread answers that link preserved fork artifacts, written through
//! the real collaboration store and capture code. No runner, model, account or network.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::{capture_into, linked_paths, participant_id, storage_base, Source, STORE_DIR};
use crate::app_state::AppState;
use crate::chat::collaboration::runner::{self, protocol};
use crate::chat::collaboration::store::{apply_run_update, execute, Ctx, Db, FrozenFacts, Post, Roster};
use crate::chat::collaboration::types::{Actor, InboxItem, Reply, Run, Snapshot, RUN_CANCELLED};

/// Participant 0, turn 1 of a stored run, with its scratch artifacts folder.
pub struct Fork {
    pub chat_id: String,
    pub run: Run,
    pub fork_chat_id: String,
    pub participant_id: String,
    /// Scratch artifacts, laid out like a fork workspace (`…/python/<fork>/artifacts`).
    pub artifacts: PathBuf,
}

fn no_workflow(_: &mut Snapshot, _: &Actor, _: &Value) -> Result<Vec<(String, InboxItem)>, String> {
    Err("no workflow in this fixture".into())
}

async fn store_file(app: &AppState) -> PathBuf {
    storage_base(app)
        .await
        .join(STORE_DIR)
        .join("collaboration.sqlite")
}

async fn with_db<T: Send + 'static>(
    app: &AppState,
    f: impl FnOnce(&Db) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let path = store_file(app).await;
    tokio::task::spawn_blocking(move || f(&Db::open(&path)?))
        .await
        .map_err(|e| e.to_string())?
}

/// Ask a question on message `m1` of `chat_id` as `requester`, exactly as the store records an
/// Ask; the fork's empty scratch folder is made under `scratch`.
pub async fn ask(
    app: &AppState,
    chat_id: &str,
    requester: &Actor,
    scratch: &Path,
) -> Result<Fork, String> {
    let (chat, actor) = (chat_id.to_string(), requester.clone());
    let run = with_db(app, move |db| {
        let ctx = Ctx {
            chat_id: chat,
            actor: actor.clone(),
            cmd: json!({
                "type": "ask",
                "request_id": uuid::Uuid::new_v4().to_string(),
                "message_id": "m1",
                "body": "Which checkpoint are we evaluating?",
            }),
            roster: Roster {
                members: vec![actor],
                agents: Vec::new(),
            },
            validated: Some("m1".into()),
            frozen: Some(FrozenFacts {
                model: "model-a".into(),
                has_anchor: true,
            }),
            reaction_digest: None,
            now: runner::now_ms(),
            workflow: no_workflow,
        };
        let effects = db.with(|conn| execute(conn, &ctx))?;
        effects
            .post
            .into_iter()
            .find_map(|post| match post {
                Post::Start {
                    run, ..
                } => Some(run),
                _ => None,
            })
            .ok_or_else(|| "the ask started no run".to_string())
    })
    .await?;
    let fork_chat_id = format!("{}{}-p0-t1", protocol::FORK_CHAT_PREFIX, run.id);
    let artifacts = scratch.join("python").join(&fork_chat_id).join("artifacts");
    tokio::fs::create_dir_all(&artifacts)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Fork {
        chat_id: chat_id.to_string(),
        participant_id: participant_id(&run.id, 0),
        fork_chat_id,
        artifacts,
        run,
    })
}

impl Fork {
    /// What the runner does before publishing `body`: preserve the fork's linked artifacts.
    pub async fn capture(&self, app: &AppState, body: &str) -> Result<(), String> {
        let linked = linked_paths(body, &self.fork_chat_id);
        if linked.is_empty() {
            return Ok(());
        }
        let source = Source {
            origin_chat_id: self.chat_id.clone(),
            run_id: self.run.id.clone(),
            participant_id: self.participant_id.clone(),
            fork_chat_id: self.fork_chat_id.clone(),
        };
        let base = storage_base(app).await;
        capture_into(&base, &self.artifacts, &source, body, &linked).await
    }

    /// Commit `body` as an answer of the run by `author_id` (the participant, unless a test
    /// forges another author); returns the reply id.
    pub async fn publish(
        &self,
        app: &AppState,
        author_id: &str,
        body: &str,
    ) -> Result<String, String> {
        let reply = Reply {
            id: format!("{}-c{}", self.run.id, uuid::Uuid::new_v4().simple()),
            author: Actor::agent(author_id, "model-a #1"),
            body: body.to_string(),
            created_at_ms: runner::now_ms(),
            mentions: Vec::new(),
            ask: None,
            run_id: Some(self.run.id.clone()),
        };
        let reply_id = reply.id.clone();
        let (chat, run) = (self.chat_id.clone(), self.run.clone());
        with_db(app, move |db| {
            db.with(|conn| apply_run_update(conn, &chat, &run, Some(reply), runner::now_ms()))
                .map(|_| ())
        })
        .await?;
        Ok(reply_id)
    }

    /// End the run without an answer, as a stop does.
    pub async fn cancel(&self, app: &AppState) -> Result<(), String> {
        let mut run = self.run.clone();
        run.status = RUN_CANCELLED.into();
        let chat = self.chat_id.clone();
        with_db(app, move |db| {
            db.with(|conn| apply_run_update(conn, &chat, &run, None, runner::now_ms()))
                .map(|_| ())
        })
        .await
    }
}
