//! Opening sessions: new ones, existing chats and copies.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::FutureExt;
use serde_json::json;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::paths::is_same;
use super::session::{delete_unused, request_id, Command, Ending, Handle, History, Session, Start};
use super::{lock, Core, CoreError, OpenRequest, Opened, Reply, Slot};
use crate::backend::{BackendError, EngineCall, Workspace};
use crate::components::catalog::Catalog;
use crate::components::sessions::Sessions;
use crate::engine::Engine;
use crate::ids::SessionId;

/// Completes when the client takes its request back.
pub type Cancelled = BoxFuture<'static, ()>;

type OpenReply = Reply<Result<Opened, CoreError>>;

/// Opens a session until the client takes the request back. Exactly one of them replies.
async fn until_cancelled<F>(
    cancelled: Cancelled,
    reply: OpenReply,
    opening: impl FnOnce(OpenReply) -> F,
) where
    F: Future<Output = ()>,
{
    let reply = Arc::new(Mutex::new(Some(reply)));
    let shared = reply.clone();
    let opening = opening(Box::new(move |result| {
        let reply = lock(&shared).take();
        if let Some(reply) = reply {
            reply(result);
        }
    }));
    tokio::pin!(opening);
    tokio::select! {
        biased;
        () = &mut opening => return,
        () = cancelled => {}
    }
    let unanswered = lock(&reply).take();
    match unanswered {
        Some(reply) => reply(Err(CoreError::Cancelled)),
        None => opening.await,
    }
}

/// Closes a session whose opening nobody waits for any more. One that was open before goes on.
struct Abandoned {
    handle: Option<Handle>,
    was_open: Option<GivenUp>,
}

impl Drop for Abandoned {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        match &self.was_open {
            None => handle.close(Ending::Closed),
            Some(given_up) if given_up.load(Ordering::Relaxed) => handle.send(Command::GiveUp),
            // The client is gone, and nothing reaches it any more.
            Some(_) => {}
        }
    }
}

/// Deletes a new chat for which no session could be started.
struct Unused(Option<(Arc<Sessions>, SessionId)>);

impl Drop for Unused {
    fn drop(&mut self) {
        if let Some((rows, id)) = self.0.take() {
            tokio::spawn(async move { delete_unused(&rows, &id).await });
        }
    }
}

/// Deletes a copy, which is never empty, unless the client gets to know it. Nobody else does.
#[derive(Default)]
struct Copy(Mutex<Option<(Arc<Sessions>, SessionId)>>);

impl Copy {
    fn set(&self, copy: Option<(Arc<Sessions>, SessionId)>) {
        *lock(&self.0) = copy;
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        if let Some((rows, id)) = lock(&self.0).take() {
            tokio::spawn(async move {
                if let Err(error) = rows.delete(&id).await {
                    tracing::warn!("a copy that nobody knows was not deleted: {error}");
                }
            });
        }
    }
}

struct Place {
    engine: Engine,
    workspace: Workspace,
    catalog: Arc<Catalog>,
}

/// An opening that the client asked for.
struct Claim {
    slot: Arc<Slot>,
    /// The client closed the session since.
    closed: CancellationToken,
    given_up: GivenUp,
}

/// Whether the client took its request back.
type GivenUp = Arc<AtomicBool>;

impl Core {
    /// `reply` is called once, whatever happens, unless the returned future is dropped: then the
    /// session is closed again.
    pub async fn new_session(
        self: Arc<Self>,
        request: OpenRequest,
        cancelled: Cancelled,
        reply: OpenReply,
    ) {
        until_cancelled(cancelled, reply, |reply| async move {
            let started = self.create(&request).await.and_then(|(id, place, root)| {
                self.start(&self.claim(&id), id, place, &request.cwd, Some(root), true)
            });
            match started {
                Ok(handle) => open(handle, None, History::Nothing, request, reply).await,
                Err(error) => reply(Err(error)),
            }
        })
        .await;
    }

    /// Creates the chat, and makes sure that its tools work where the client works.
    async fn create(
        &self,
        request: &OpenRequest,
    ) -> Result<(SessionId, Place, PathBuf), CoreError> {
        let place = self.place(&request.cwd).await?;
        if !place.catalog.has_usable_model() {
            return Err(CoreError::NoModel);
        }
        let create = json!({"client_request_id": request_id()});
        let reply = place
            .engine
            .call(EngineCall::post("/chats", create))
            .await?;
        if !reply.is_success() {
            return Err(CoreError::Failed(reply.error_text()));
        }
        let id: SessionId = reply.body["chat_id"]
            .as_str()
            .and_then(|chat| SessionId::new(chat, &place.workspace.project.id).ok())
            .ok_or_else(|| CoreError::Failed("Refact did not name the new chat".into()))?;
        let mut unused = Unused(Some((self.rows.clone(), id.clone())));
        if place.workspace.worktree.is_some() {
            move_to(&place.workspace, &place.engine, &id).await?;
        }
        // From here on the session deletes it.
        unused.0 = None;
        let root = place.workspace.root().to_owned();
        Ok((id, place, root))
    }

    /// Opens an existing chat. With `replay`, the client gets the conversation before the reply,
    /// without it what it missed since it was here last, after the reply. A later
    /// [`Core::close`] ends this, whether or not the returned future has started.
    pub fn open_session(
        self: Arc<Self>,
        id: SessionId,
        request: OpenRequest,
        replay: bool,
        cancelled: Cancelled,
        reply: OpenReply,
    ) -> impl Future<Output = ()> + Send + 'static {
        let claim = self.claim(&id);
        let given_up = claim.given_up.clone();
        let cancelled = cancelled.inspect(move |()| given_up.store(true, Ordering::Relaxed));
        async move {
            until_cancelled(cancelled.boxed(), reply, |reply| {
                self.reopen(claim, id, request, replay, reply)
            })
            .await;
        }
    }

    async fn reopen(
        self: &Arc<Self>,
        claim: Claim,
        id: SessionId,
        request: OpenRequest,
        replay: bool,
        reply: OpenReply,
    ) {
        if let Err(error) = self.known(&id) {
            reply(Err(error));
            return;
        }
        let _opening = claim.slot.opening.lock().await;
        let history = if replay {
            History::Whole
        } else {
            History::Nothing
        };
        if let Some(handle) = claim.slot.live() {
            let was_open = Some(claim.given_up.clone());
            open(handle, was_open, history, request, reply).await;
            return;
        }
        let find = async {
            if let Some(earlier) = claim.slot.handle() {
                earlier.over().await;
            }
            let place = self.find(&id, &request.cwd).await?;
            let seen = match &self.seen {
                Some(notes) if !replay => notes.load(&id).await,
                _ => None,
            };
            Ok((place, seen))
        };
        let found = tokio::select! {
            found = find => found,
            () = claim.closed.cancelled() => Err(CoreError::Cancelled),
        };
        let started = found.and_then(|(place, seen)| {
            let handle = self.start(&claim, id, place, &request.cwd, None, false)?;
            Ok((handle, seen.map(Box::new).map_or(history, History::Since)))
        });
        match started {
            Ok((handle, history)) => open(handle, None, history, request, reply).await,
            Err(error) => reply(Err(error)),
        }
    }

    async fn find(&self, id: &SessionId, cwd: &Path) -> Result<Place, CoreError> {
        self.backend.start().await?;
        let project = self.rows.project(id).await?;
        let mut place = self.place(cwd).await?;
        if place.workspace.project.id != project.id {
            let is_near = |folder: &Path| cwd.starts_with(folder) || folder.starts_with(cwd);
            if !is_near(&project.root) {
                // The chat's worktree may have become a project of its own since.
                let row = self.rows.get(std::slice::from_ref(id)).await?;
                if !row.iter().any(|row| is_near(&row.cwd)) {
                    return Err(CoreError::Invalid(format!(
                        "This session belongs to {}",
                        project.root.display()
                    )));
                }
            }
            place = self.place(&project.root).await?;
        }
        self.backend
            .open_chat(&project.id, id.chat_id())
            .await
            .map_err(|error| match error {
                BackendError::ChatNotFound(_) => CoreError::SessionNotFound(id.clone()),
                other => other.into(),
            })?;
        Ok(place)
    }

    /// Copies the chat up to and including `last_message`, or whole, and opens the copy, which works
    /// where the client does.
    pub async fn fork(
        self: Arc<Self>,
        id: SessionId,
        last_message: Option<String>,
        request: OpenRequest,
        cancelled: Cancelled,
        reply: OpenReply,
    ) {
        let unknown = Arc::new(Copy::default());
        let answered = unknown.clone();
        let reply: OpenReply = Box::new(move |result| {
            if result.is_ok() {
                answered.set(None);
            }
            reply(result);
        });
        until_cancelled(cancelled, reply, |reply| async move {
            if let Err(error) = self.known(&id) {
                return reply(Err(error));
            }
            let created = |copy: &SessionId| unknown.set(Some((self.rows.clone(), copy.clone())));
            let copied = self
                .copy(&id, last_message.as_deref(), &request.cwd, created)
                .await;
            let started = copied.and_then(|(copy, place, root)| {
                let claim = self.claim(&copy);
                self.start(&claim, copy, place, &request.cwd, Some(root), false)
            });
            match started {
                Ok(handle) => open(handle, None, History::Nothing, request, reply).await,
                Err(error) => reply(Err(error)),
            }
        })
        .await;
    }

    async fn copy(
        &self,
        id: &SessionId,
        last_message: Option<&str>,
        cwd: &Path,
        created: impl FnOnce(&SessionId),
    ) -> Result<(SessionId, Place, PathBuf), CoreError> {
        self.backend.start().await?;
        let project = self.rows.project(id).await?;
        let mut place = self.place(cwd).await?;
        let wanted = place.workspace.clone();
        let rows = self.rows.get(std::slice::from_ref(id)).await?;
        let is_there = rows.iter().any(|row| is_same(&row.cwd, wanted.root()));
        if wanted.project.id != project.id {
            if !is_there {
                return Err(CoreError::Invalid(format!(
                    "This session belongs to {}. A copy of it cannot work in {}",
                    project.root.display(),
                    wanted.root().display()
                )));
            }
            place = self.place(&project.root).await?;
            place.workspace.cwd = wanted.cwd.clone();
        }
        let copy = self.rows.fork(id, last_message, created).await?;
        if !is_there {
            move_to(&wanted, &place.engine, &copy).await?;
        }
        Ok((copy, place, wanted.root().to_owned()))
    }

    async fn place(&self, cwd: &Path) -> Result<Place, CoreError> {
        if !cwd.is_absolute() {
            return Err(CoreError::Invalid(
                "The working directory must be an absolute path".into(),
            ));
        }
        self.backend.start().await?;
        let workspace = self.backend.open_workspace(cwd).await?;
        if self.client.features().is_air() {
            self.backend.hide_records(&workspace.project.root).await;
        }
        let engine = Engine::new(self.backend.clone(), &workspace.project.id);
        let catalog = self.catalog(&engine).await?;
        Ok(Place {
            engine,
            workspace,
            catalog,
        })
    }

    fn claim(&self, id: &SessionId) -> Claim {
        let slot = lock(&self.slots).entry(id.clone()).or_default().clone();
        let closed = lock(&slot.state).closed.clone();
        Claim {
            slot,
            closed,
            given_up: GivenUp::default(),
        }
    }

    fn start(
        self: &Arc<Self>,
        claim: &Claim,
        id: SessionId,
        place: Place,
        cwd: &Path,
        expected_root: Option<PathBuf>,
        unused: bool,
    ) -> Result<Handle, CoreError> {
        // Held to the end, so that the client closes the session either before it starts or after.
        let mut state = lock(&claim.slot.state);
        if claim.closed.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        self.watch_rows(&place.workspace.project);
        let handle = Session::start(Start {
            id,
            engine: place.engine,
            client: self.client.clone(),
            cwd: cwd.to_owned(),
            workspace: place.workspace,
            catalog: place.catalog,
            children: self.children.clone(),
            rows: self.rows.clone(),
            seen: self.seen.clone(),
            expected_root,
            unused,
        });
        state.handle = Some(handle.clone());
        self.started.send_modify(|started| *started += 1);
        Ok(handle)
    }
}

async fn open(
    handle: Handle,
    was_open: Option<GivenUp>,
    history: History,
    request: OpenRequest,
    reply: OpenReply,
) {
    let (done, finished) = oneshot::channel();
    handle.send(Command::Open {
        history,
        servers: request.servers,
        servers_wait: request.servers_wait,
        skill_roots: request.skill_roots,
        reply: Box::new(move |result| {
            let is_open = result.is_ok();
            reply(result);
            let _ = done.send(is_open);
        }),
    });
    let mut abandoned = Abandoned {
        handle: Some(handle),
        was_open,
    };
    if finished.await == Ok(true) {
        abandoned.handle = None;
    }
}

/// Attaches the chat to the worktree, or detaches it from its own if the client works in none.
async fn move_to(workspace: &Workspace, engine: &Engine, id: &SessionId) -> Result<(), CoreError> {
    let patch = match &workspace.worktree {
        Some(worktree) => json!({"worktree_id": worktree.id}),
        None => json!({"worktree": null}),
    };
    let body = json!({
        "type": "set_params",
        "client_request_id": request_id(),
        "patch": patch,
    });
    let path = format!("/chats/{}/commands", id.chat_id());
    let error = match engine.call(EngineCall::post(path, body)).await {
        Ok(reply) if reply.is_success() => return Ok(()),
        Ok(reply) => reply.error_text(),
        Err(error) => error.to_string(),
    };
    Err(CoreError::Failed(format!(
        "The new chat cannot work in {}: {error}",
        workspace.root().display()
    )))
}
