//! Session-local immutable skill snapshots. Wire pins and review IDs are not authority.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

use refact_chat_api::{ActiveSkill, SkillActivationOrigin};
use refact_skills::pack_source::{self, ResolvedPack, SourceRequest};
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{app_state::AppState, chat::types::ChatSession, worktrees::scope::ExecutionScope};
use super::{extensions_marketplace, skill_activation, skill_review, skill_sources};

const LIFETIME: Duration = Duration::from_secs(60 * 60);
const REVIEW_LIFETIME: Duration = Duration::from_secs(300);
const MAX_SNAPSHOTS: usize = 4;
static SNAPSHOT_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
pub(crate) const SKILL_PREFIX: &str = "temporary:";

#[derive(Default)]
pub(crate) struct SessionCache {
    active: Vec<Snapshot>,
    pending: Option<Prepared>,
    next_invocation: Option<ActiveSkill>,
    save_review: Option<(Uuid, Uuid, Instant, skill_review::StagedInstall)>,
    candidates: std::collections::VecDeque<(Instant, PathBuf, String, SourceRequest)>,
    workspace_search_nonce: std::sync::OnceLock<Uuid>,
}

impl SessionCache {
    pub(crate) fn workspace_search_nonce(&self) -> Uuid {
        *self.workspace_search_nonce.get_or_init(Uuid::new_v4)
    }

    pub(crate) fn remember_candidate(&mut self, project: &Path, id: &str, request: &SourceRequest) {
        self.candidates
            .retain(|(at, _, key, _)| at.elapsed() < REVIEW_LIFETIME && key != id);
        if self.candidates.len() >= 64 {
            self.candidates.pop_front();
        }
        self.candidates.push_back((
            Instant::now(),
            project.to_owned(),
            id.to_owned(),
            request.clone(),
        ));
    }

    pub(crate) fn candidate(&self, project: &Path, id: &str) -> Option<SourceRequest> {
        self.candidates
            .iter()
            .find(|(at, root, key, _)| {
                at.elapsed() < REVIEW_LIFETIME && root == project && key == id
            })
            .map(|(_, _, _, request)| request.clone())
    }

    pub(crate) fn take_next_invocation(&mut self) -> Option<ActiveSkill> {
        self.next_invocation.take()
    }

    pub(crate) fn clear(&mut self) {
        self.pending = None;
        self.next_invocation = None;
        self.save_review = None;
        self.active.clear();
        self.candidates.clear();
        self.workspace_search_nonce.take();
    }
}

struct Snapshot {
    id: Uuid,
    scope: Option<ExecutionScope>,
    project: PathBuf,
    _root: tempfile::TempDir,
    _slot: tokio::sync::SemaphorePermit<'static>,
    pack: Arc<ResolvedPack>,
    source: skill_sources::InstallOrigin,
    digest: String,
    pin: ActiveSkill,
    deadline: Instant,
    lifetime: CancellationToken,
    saved: bool,
    tools_authorized: bool,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.lifetime.cancel();
    }
}

pub(crate) struct Prepared {
    snapshot: Snapshot,
    activation: skill_activation::Activation,
    pub review: skill_review::SnapshotReview,
    review_deadline: Instant,
}

pub(crate) fn scope_project(
    scope: Option<&ExecutionScope>,
    pinned_project: Option<&Path>,
) -> Result<PathBuf, String> {
    let project = match scope {
        Some(scope) => {
            scope
                .ensure_active_root()
                .map_err(|_| "Skill checkout is unavailable")?;
            scope.effective_root()
        }
        None => pinned_project.ok_or("Open a project before enabling a skill")?,
    };
    dunce::canonicalize(project).map_err(|_| "Skill project is unavailable".into())
}

pub(crate) async fn chat_project(
    session: &Arc<Mutex<ChatSession>>,
    scope: Option<&ExecutionScope>,
) -> Result<PathBuf, String> {
    let live = session.lock().await;
    if ExecutionScope::from_thread(&live.thread).as_ref() != scope {
        return Err("Skill chat checkout changed".into());
    }
    scope_project(scope, live.work_project_root.as_deref())
}

pub(crate) async fn prepare(
    pack: ResolvedPack,
    source: skill_sources::InstallOrigin,
    scope: Option<ExecutionScope>,
    project: PathBuf,
    chat: &str,
    origin: SkillActivationOrigin,
    arguments: &str,
) -> Result<Prepared, String> {
    let slot = SNAPSHOT_SLOTS
        .try_acquire()
        .map_err(|_| "Temporary skill cache is full")?;
    let mut review = skill_review::describe(
        &pack,
        &format!("{} / {}", source.review_origin, pack.metadata.path),
        None,
        source.public_preview,
    )?;
    // Validate that these bytes also have enough provenance for eventual publication.
    let (selector, _) = source.provenance(&pack)?;
    let privacy_paths = match selector {
        refact_skills::provenance::RequestedSelector::Workspace {
            root,
            path,
        } => pack
            .files
            .keys()
            .map(|file| Path::new(&root).join(&path).join(file))
            .collect(),
        _ => Vec::new(),
    };
    let pack = Arc::new(pack);
    let payload = pack.clone();
    let root = tokio::task::spawn_blocking(move || materialize(&payload))
        .await
        .map_err(|_| "Skill cache is unavailable")??;
    let id = Uuid::new_v4();
    let mut runtime_pack = pack.skill.clone();
    runtime_pack.full.skill_dir =
        dunce::canonicalize(root.path()).map_err(|_| "Skill cache is unavailable")?;
    runtime_pack.path = runtime_pack.full.skill_dir.join("SKILL.md");
    let mut activation =
        skill_activation::activate_temporary(&runtime_pack, id, origin, arguments, chat, &project)
            .await?;
    activation.context_paths.extend(privacy_paths);
    review.invocation = Some(activation.invocation_review());
    let lifetime = CancellationToken::new();
    activation.temporary_lifetime = Some(lifetime.clone());
    Ok(Prepared {
        snapshot: Snapshot {
            id,
            scope,
            project,
            _root: root,
            _slot: slot,
            pack,
            source,
            digest: review.report.digest.clone(),
            pin: activation.pin.clone(),
            deadline: Instant::now() + LIFETIME,
            lifetime,
            saved: false,
            tools_authorized: false,
        },
        activation,
        review,
        review_deadline: Instant::now() + REVIEW_LIFETIME,
    })
}

fn materialize(pack: &ResolvedPack) -> Result<tempfile::TempDir, String> {
    let root = tempfile::Builder::new()
        .prefix("refact-chat-skill-")
        .tempdir()
        .map_err(|_| "Cannot create private skill cache")?;
    for (relative, bytes) in &pack.files {
        skill_review::validate_payload_path(relative)?;
        let file = root.path().join(relative);
        std::fs::create_dir_all(file.parent().ok_or("Invalid skill cache path")?)
            .map_err(|_| "Cannot create skill cache directory")?;
        std::fs::write(&file, bytes).map_err(|_| "Cannot write skill cache")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if pack.executable.contains(relative) {
                0o500
            } else {
                0o400
            };
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode))
                .map_err(|_| "Cannot protect staged skill bytes")?;
        }
    }
    Ok(root)
}

impl Prepared {
    fn valid_for(&self, live: &ChatSession, project: &Path) -> bool {
        Instant::now() < self.review_deadline && self.snapshot.in_scope(live, project)
    }

    pub(crate) fn id(&self) -> Uuid {
        self.snapshot.id
    }
}

impl Snapshot {
    fn in_scope(&self, live: &ChatSession, project: &Path) -> bool {
        !live.closed
            && self.scope == ExecutionScope::from_thread(&live.thread)
            && self.project == project
            && scope_project(self.scope.as_ref(), live.work_project_root.as_deref())
                .is_ok_and(|current| current == self.project)
    }

    fn active_in(&self, live: &ChatSession, project: &Path) -> bool {
        self.in_scope(live, project)
            && Instant::now() < self.deadline
            && !self.lifetime.is_cancelled()
            && live
                .thread
                .active_skills
                .as_ref()
                .is_some_and(|pins| pins.contains(&self.pin))
    }

    fn view(&self) -> SnapshotView {
        SnapshotView {
            snapshot_id: self.id,
            name: self.pack.metadata.name.clone(),
            revision: self.pack.metadata.revision.clone(),
            digest: self.digest.clone(),
            source: self.source.review_origin.clone(),
            saved: self.saved,
            has_tools: self.pack.files.contains_key("tools.json"),
            tools_authorized: self.tools_authorized,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct SnapshotView {
    pub snapshot_id: Uuid,
    pub name: String,
    pub revision: String,
    pub digest: String,
    pub source: String,
    pub saved: bool,
    pub has_tools: bool,
    pub tools_authorized: bool,
}

pub(crate) async fn enable(
    live_session: &Arc<Mutex<ChatSession>>,
    project: &Path,
    prepared: Prepared,
) -> Result<SnapshotView, String> {
    let root = prepared
        .activation
        .companion_dir
        .as_deref()
        .ok_or("Skill cache is unavailable")?;
    check_payload(root, &prepared.snapshot.pack).await?;
    let mut live = live_session.lock().await;
    eligible(&live)?;
    if !prepared.valid_for(&live, project) {
        return Err("Skill review expired or chat project changed".into());
    }
    let Prepared {
        mut snapshot,
        activation,
        ..
    } = prepared;
    let active = &live.temporary_skills.active;
    let same_name = |old: &Snapshot| old.pin.id == snapshot.pin.id;
    if active.len() >= MAX_SNAPSHOTS && !active.iter().any(same_name) {
        return Err("This chat has reached its temporary skill cache limit".into());
    }
    if activation.pin.origin == SkillActivationOrigin::Slash && activation.requires_invocation() {
        if live.runner_lease.is_some() {
            return Err("Finish the current reply before enabling this extended skill".into());
        }
        if live
            .temporary_skills
            .next_invocation
            .as_ref()
            .is_some_and(|pin| pin.id != snapshot.pin.id)
        {
            return Err("The chat already has a queued extended skill invocation".into());
        }
        live.apply_skill_activation(activation)?;
        live.temporary_skills.next_invocation = Some(snapshot.pin.clone());
    } else {
        live.admit_skill_invocation(activation)?;
    }
    if live.temporary_skills.active.iter().any(same_name) {
        live.temporary_skills.save_review = None;
        if live
            .temporary_skills
            .next_invocation
            .as_ref()
            .is_some_and(|pin| pin.id == snapshot.pin.id)
            && live.temporary_skills.next_invocation.as_ref() != Some(&snapshot.pin)
        {
            live.temporary_skills.next_invocation = None;
        }
    }
    live.temporary_skills.active.retain(|old| !same_name(old));
    let deadline = Instant::now() + LIFETIME;
    snapshot.deadline = deadline;
    let view = snapshot.view();
    let lifetime = snapshot.lifetime.clone();
    live.temporary_skills.active.push(snapshot);
    drop(live);
    spawn_expiry(
        Arc::downgrade(live_session),
        view.snapshot_id,
        deadline,
        Some(lifetime),
    );
    Ok(view)
}

fn spawn_expiry(
    session: Weak<Mutex<ChatSession>>,
    id: Uuid,
    deadline: Instant,
    active: Option<CancellationToken>,
) {
    tokio::spawn(async move {
        if let Some(lifetime) = &active {
            tokio::select! {
                _ = lifetime.cancelled() => return,
                _ = tokio::time::sleep_until(deadline) => {},
            }
            lifetime.cancel();
        } else {
            tokio::time::sleep_until(deadline).await;
        }
        if let Some(session) = session.upgrade() {
            let mut live = session.lock().await;
            if active.is_none() {
                if live
                    .temporary_skills
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.id() == id)
                {
                    live.temporary_skills.pending = None;
                }
            } else {
                revoke(&mut live, id);
            }
        }
    });
}

fn revoke(live: &mut ChatSession, id: Uuid) {
    let Some(index) = live.temporary_skills.active.iter().position(|s| s.id == id) else {
        return;
    };
    let snapshot = live.temporary_skills.active.remove(index);
    if live.temporary_skills.next_invocation.as_ref() == Some(&snapshot.pin) {
        live.temporary_skills.next_invocation = None;
    }
    if live
        .temporary_skills
        .save_review
        .as_ref()
        .is_some_and(|(_, snapshot, _, _)| *snapshot == id)
    {
        live.temporary_skills.save_review = None;
    }
    let mut pins = live.thread.active_skills.clone().unwrap_or_default();
    pins.retain(|pin| pin != &snapshot.pin);
    live.active_skill_instances
        .retain(|activation| activation.temporary_snapshot != Some(id));
    live.install_skill_pins(pins);
}

async fn check_payload(path: &Path, pack: &ResolvedPack) -> Result<(), String> {
    if dunce::canonicalize(path).ok().as_deref() != Some(path) {
        return Err("Skill cache is unavailable".into());
    }
    let current = pack_source::installed_tree(path, "")
        .await
        .map_err(|_| "Skill cache is unavailable")?;
    if current.paths().count() != pack.files.len()
        || pack.files.iter().any(|(file, bytes)| {
            current.file(file) != Some(bytes.as_slice())
                || current.is_executable(file) != pack.executable.contains(file)
        })
    {
        return Err("The temporary skill cache changed".into());
    }
    Ok(())
}

pub(crate) async fn resolve_pin(
    _app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    pin: &ActiveSkill,
) -> Result<skill_activation::Activation, String> {
    let scope = ExecutionScope::from_thread(&session.lock().await.thread);
    let project = chat_project(&session, scope.as_ref()).await?;
    let (activation, root, pack) = {
        let live = session.lock().await;
        let s = live
            .temporary_skills
            .active
            .iter()
            .find(|s| &s.pin == pin && s.active_in(&live, &project))
            .ok_or("Temporary skill is not active in this chat and project")?;
        let activation = live
            .active_skill_instances
            .iter()
            .find(|active| active.temporary_snapshot == Some(s.id) && &active.pin == pin)
            .ok_or("Temporary skill activation is unavailable")?;
        (
            activation.clone(),
            activation
                .companion_dir
                .clone()
                .ok_or("Skill cache is unavailable")?,
            s.pack.clone(),
        )
    };
    if let Err(error) = check_payload(&root, &pack).await {
        revoke(
            &mut *session.lock().await,
            activation.temporary_snapshot.unwrap(),
        );
        return Err(error);
    }
    let live = session.lock().await;
    if !live
        .temporary_skills
        .active
        .iter()
        .any(|s| Some(s.id) == activation.temporary_snapshot && s.active_in(&live, &project))
    {
        return Err("Temporary skill expired or chat scope changed".into());
    }
    Ok(activation)
}

// Human-only review and commit operations; an HTTP stage never activates a pack.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnableRequest {
    source: String,
    git_ref: Option<String>,
    path: Option<String>,
    candidate_id: Option<String>,
    #[serde(default)]
    allow_network: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Approval {
    stage_id: Uuid,
    digest: String,
}

#[derive(Serialize)]
pub(crate) struct ReviewResponse {
    stage_id: Uuid,
    review: skill_review::SnapshotReview,
}

fn eligible(live: &ChatSession) -> Result<(), String> {
    if live.closed
        || !live.active_command.allowed_tools.is_empty()
        || matches!(
            live.thread.link_type.as_deref(),
            Some("subagent" | "delegate" | "task_agent")
        )
        || live
            .thread
            .task_meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
    {
        return Err("Temporary skills require an open, unrestricted top-level chat".into());
    }
    Ok(())
}

pub(crate) async fn target(
    app: &AppState,
    chat: &str,
) -> Result<(Arc<Mutex<ChatSession>>, Option<ExecutionScope>, PathBuf), String> {
    let session = app
        .chat
        .sessions
        .committed_session(chat)
        .ok_or("Open the chat first")?;
    let scope = {
        let live = session.lock().await;
        eligible(&live)?;
        ExecutionScope::from_thread(&live.thread)
    };
    if crate::tools::tools_list::chat_has_parent_agent(app, chat).await {
        return Err("Temporary skills require a top-level chat".into());
    }
    let project = chat_project(&session, scope.as_ref()).await?;
    Ok((session, scope, project))
}

pub(crate) async fn stage_for_user(
    app: &AppState,
    chat: &str,
    req: EnableRequest,
) -> Result<ReviewResponse, String> {
    let (session, scope, project) = target(app, chat).await?;
    let model = session.lock().await.effective_thread().model;
    let input = skill_sources::parse(
        app,
        SourceRequest {
            source: req.source,
            git_ref: req.git_ref,
            path: req.path,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    let resolved = (skill_sources::SourceContext {
        app,
        project: &project,
        network: req.allow_network,
        model: Some(&model),
    })
    .resolve(input)
    .await
    .map_err(|e| e.to_string())?;
    let pack = pack_source::select(resolved.packs, req.candidate_id.as_deref())
        .map_err(|e| e.to_string())?;
    let prepared = prepare(
        pack,
        resolved.install_origin,
        scope,
        project.clone(),
        chat,
        SkillActivationOrigin::Slash,
        "",
    )
    .await?;
    let id = prepared.id();
    let deadline = prepared.review_deadline;
    let review = prepared.review.clone();
    let mut live = session.lock().await;
    eligible(&live)?;
    if !prepared.valid_for(&live, &project) {
        return Err("Chat project changed".into());
    }
    live.temporary_skills.pending = Some(prepared);
    drop(live);
    spawn_expiry(Arc::downgrade(&session), id, deadline, None);
    Ok(ReviewResponse {
        stage_id: id,
        review,
    })
}

pub(crate) async fn enable_for_user(
    app: &AppState,
    chat: &str,
    req: Approval,
) -> Result<SnapshotView, String> {
    let (session, _, project) = target(app, chat).await?;
    let prepared = {
        let mut live = session.lock().await;
        eligible(&live)?;
        let pending = live
            .temporary_skills
            .pending
            .as_ref()
            .filter(|p| {
                p.id() == req.stage_id
                    && p.snapshot.digest == req.digest
                    && p.valid_for(&live, &project)
            })
            .ok_or("Activation approval does not match a current review")?;
        if pending.activation.requires_invocation() && live.runner_lease.is_some() {
            return Err("Finish the current reply before enabling this extended skill".into());
        }
        live.temporary_skills.pending.take().unwrap()
    };
    enable(&session, &project, prepared).await
}

pub(crate) async fn list_for_user(app: &AppState, chat: &str) -> Result<Vec<SnapshotView>, String> {
    let (session, _, project) = target(app, chat).await?;
    let pins = {
        let live = session.lock().await;
        live.temporary_skills
            .active
            .iter()
            .filter(|s| s.active_in(&live, &project))
            .map(|s| s.pin.clone())
            .collect::<Vec<_>>()
    };
    for pin in pins {
        let _ = resolve_pin(app, &session, &pin).await;
    }
    let live = session.lock().await;
    Ok(live
        .temporary_skills
        .active
        .iter()
        .filter(|s| s.active_in(&live, &project))
        .map(Snapshot::view)
        .collect())
}

fn exact<'a>(
    live: &'a ChatSession,
    project: &Path,
    id: Uuid,
    digest: &str,
) -> Result<&'a Snapshot, String> {
    eligible(live)?;
    live.temporary_skills
        .active
        .iter()
        .find(|s| s.id == id && s.digest == digest && s.active_in(live, project))
        .ok_or_else(|| "Snapshot is not active in this chat and project".into())
}

pub(crate) async fn stage_save(
    app: &AppState,
    chat: &str,
    req: Approval,
) -> Result<ReviewResponse, String> {
    let (session, _, project) = target(app, chat).await?;
    let (pin, pack, origin) = {
        let live = session.lock().await;
        let s = exact(&live, &project, req.stage_id, &req.digest)?;
        (s.pin.clone(), s.pack.clone(), s.source.clone())
    };
    resolve_pin(app, &session, &pin).await?;
    let (stage, review) = extensions_marketplace::prepare_resolved_install(
        app,
        &project,
        "local",
        pack.metadata.candidate_id.clone(),
        Default::default(),
        false,
        origin,
        (*pack).clone(),
    )
    .await?;
    if review.report.digest != req.digest {
        return Err("Activated snapshot digest changed".into());
    }
    let id = Uuid::new_v4();
    let deadline = Instant::now() + REVIEW_LIFETIME;
    let mut live = session.lock().await;
    exact(&live, &project, req.stage_id, &req.digest)?;
    live.temporary_skills.save_review = Some((id, req.stage_id, deadline, stage));
    drop(live);
    let owner = Arc::downgrade(&session);
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        if let Some(session) = owner.upgrade() {
            let mut live = session.lock().await;
            if live
                .temporary_skills
                .save_review
                .as_ref()
                .is_some_and(|(stage, ..)| *stage == id)
            {
                live.temporary_skills.save_review = None;
            }
        }
    });
    Ok(ReviewResponse {
        stage_id: id,
        review,
    })
}

pub(crate) async fn save(
    app: &AppState,
    chat: &str,
    req: Approval,
) -> Result<SnapshotView, String> {
    let (session, _, project) = target(app, chat).await?;
    let reviewed = |live: &ChatSession| {
        live.temporary_skills
            .save_review
            .as_ref()
            .filter(|(id, _, deadline, stage)| {
                *id == req.stage_id && Instant::now() < *deadline && stage.digest == req.digest
            })
            .map(|(_, id, _, _)| *id)
            .ok_or("Save approval does not match a current review")
    };
    let pin = {
        let live = session.lock().await;
        exact(&live, &project, reviewed(&live)?, &req.digest)?
            .pin
            .clone()
    };
    resolve_pin(app, &session, &pin).await?;
    let mut live = session.lock().await;
    let id = reviewed(&live)?;
    exact(&live, &project, id, &req.digest)?;
    let (_, _, _, stage) = live.temporary_skills.save_review.take().unwrap();
    // Serialize the durable write and marking this exact snapshot saved against session mutation.
    extensions_marketplace::promote_skill(app, stage).await?;
    let snapshot = live
        .temporary_skills
        .active
        .iter_mut()
        .find(|s| s.id == id)
        .unwrap();
    snapshot.saved = true;
    Ok(snapshot.view())
}

pub(crate) fn tool_grant(
    live: &ChatSession,
    pin: &ActiveSkill,
    active: &crate::python_tool::skill_tools::ActiveSkillRevision,
) -> Option<(
    crate::python_tool::skill_tools::SkillToolGrant,
    CancellationToken,
)> {
    let snapshot = live
        .temporary_skills
        .active
        .iter()
        .find(|snapshot| &snapshot.pin == pin)?;
    if !snapshot.tools_authorized || !snapshot.active_in(live, &snapshot.project) {
        return None;
    }
    Some((
        make_grant(snapshot, active.clone()).ok()?,
        snapshot.lifetime.child_token(),
    ))
}

fn make_grant(
    snapshot: &Snapshot,
    active: crate::python_tool::skill_tools::ActiveSkillRevision,
) -> Result<crate::python_tool::skill_tools::SkillToolGrant, String> {
    use sha2::{Digest, Sha256};
    let manifest = snapshot
        .pack
        .files
        .get("tools.json")
        .ok_or("This skill declares no tools")?;
    let parsed = refact_skills::tool_manifest::SkillToolManifest::parse(manifest)
        .map_err(|e| e.to_string())?;
    let mut entrypoints = std::collections::BTreeMap::new();
    for tool in parsed.inventory() {
        let bytes = snapshot
            .pack
            .files
            .get(&tool.entrypoint)
            .ok_or("Missing skill tool entrypoint")?;
        if !tool.entrypoint.ends_with(".py")
            || bytes.len() > 64 * 1024
            || std::str::from_utf8(bytes).is_err()
        {
            return Err("Invalid skill tool entrypoint".into());
        }
        entrypoints.insert(tool.entrypoint.clone(), Sha256::digest(bytes).into());
    }
    Ok(crate::python_tool::skill_tools::SkillToolGrant {
        active,
        manifest_sha256: Sha256::digest(manifest).into(),
        entrypoints,
    })
}

pub(crate) async fn authorize_tools(
    app: &AppState,
    chat: &str,
    req: Approval,
) -> Result<SnapshotView, String> {
    if !cfg!(unix) {
        return Err("Skill tools are unavailable on this host".into());
    }
    let (session, scope, project) = target(app, chat).await?;
    let pin = exact(&*session.lock().await, &project, req.stage_id, &req.digest)?
        .pin
        .clone();
    let activation = resolve_pin(app, &session, &pin).await?;
    let identity = crate::python_tool::skill_tools::identity(
        &activation,
        chat,
        scope.map(|scope| scope.effective_root().to_owned()),
    )
    .ok_or("Skill cache unavailable")?;
    let mut live = session.lock().await;
    let snapshot = exact(&live, &project, req.stage_id, &req.digest)?;
    make_grant(snapshot, identity)?;
    let snapshot = live
        .temporary_skills
        .active
        .iter_mut()
        .find(|s| s.id == req.stage_id)
        .unwrap();
    snapshot.tools_authorized = true;
    Ok(snapshot.view())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn temporary_skill_expiry_drops_payload_and_cancels_grants() {
        let workspace = tempfile::tempdir().unwrap();
        let project = dunce::canonicalize(workspace.path()).unwrap();
        let source = project.join("pack");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(
            source.join("SKILL.md"),
            "---\nname: fixture\ndescription: Expiry fixture\n---\nExample",
        )
        .unwrap();
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let mut chat = ChatSession::new("expiry".into());
        chat.work_project_root = Some(project.clone());
        let session = Arc::new(Mutex::new(chat));
        let input = skill_sources::parse(
            &app,
            SourceRequest {
                source: "pack".into(),
                git_ref: None,
                path: None,
            },
        )
        .await
        .unwrap();
        let resolved = (skill_sources::SourceContext {
            app: &app,
            project: &project,
            network: false,
            model: None,
        })
        .resolve(input)
        .await
        .unwrap();
        let pack = pack_source::select(resolved.packs, None).unwrap();
        let staged = prepare(
            pack,
            resolved.install_origin,
            None,
            project.clone(),
            "expiry",
            SkillActivationOrigin::Slash,
            "",
        )
        .await
        .unwrap();
        let path = staged.activation.companion_dir.clone().unwrap();
        let lifetime = staged.snapshot.lifetime.clone();
        let pin = staged.activation.pin.clone();
        let view = enable(&session, &project, staged).await.unwrap();
        assert!(path.is_dir());
        spawn_expiry(
            Arc::downgrade(&session),
            view.snapshot_id,
            Instant::now(),
            Some(lifetime.clone()),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(lifetime.is_cancelled());
        assert!(resolve_pin(&app, &session, &pin).await.is_err());
        assert!(session.lock().await.active_skill_instances.is_empty());
    }
}
