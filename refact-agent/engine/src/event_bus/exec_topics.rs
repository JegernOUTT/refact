use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use refact_runtime_api::event_bus::exec_payloads::{
    ExecListPayload, ExecOutputChunk, ExecOutputMode, ExecOutputPayload, ExecProcessDelta,
    ExecProcessDetails, ExecProcessPayload, ExecProcessRow, ExecProcessStatus, ExecStream,
};
use refact_runtime_api::event_bus::{ErrorCode, GapReason, Scope, Topic, TopicKey};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

use crate::app_state::AppState;
use crate::exec::{
    types::normalize_workspace_path, ExecOutputChunk as RegistryChunk, ExecOutputStream,
    ExecProcessFilter, ExecProcessId, ExecProcessSnapshot, ExecRegistry, ExecStatus,
};
use crate::http::routers::v1::exec::{
    active_workspace, authorize_process_inner, chat_worktree_workspace,
};

use super::device::scope_id;
use super::hub::{Hub, Partition};

const RAW_TAIL_BYTES: usize = 256 * 1024;
const TRANSCRIPT_TAIL_CHUNKS: usize = 1000;
const TRANSCRIPT_TAIL_BYTES: usize = 256 * 1024;
const DELTA_TEXT_BYTES: usize = 24 * 1024;
const DELTA_CHUNKS: usize = 64;

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    let Scope::Project {
        chat_id,
        resource_id,
        variant,
        ..
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    if chat_id.as_deref().is_some_and(|id| !scope_id(id)) {
        return Err(ErrorCode::InvalidScope);
    }
    match key.topic {
        Topic::ExecList if resource_id.is_none() && variant.is_none() => Ok(()),
        Topic::ExecProcess
            if resource_id.as_deref().is_some_and(scope_id)
                && matches!(variant.as_deref(), Some("raw" | "transcript")) =>
        {
            Ok(())
        }
        _ => Err(ErrorCode::InvalidScope),
    }
}

pub(crate) async fn admit(app: &AppState, key: &TopicKey) -> Result<(), ErrorCode> {
    validate(key)?;
    match &key.scope {
        Scope::Project {
            resource_id: Some(id),
            chat_id,
            ..
        } => process_access(app, &ExecProcessId(id.clone()), chat_id.as_deref())
            .await
            .map(|_| ()),
        _ => Ok(()),
    }
}

async fn process_access(
    app: &AppState,
    id: &ExecProcessId,
    chat_id: Option<&str>,
) -> Result<ExecProcessSnapshot, ErrorCode> {
    if app.runtime.exec_registry.get(id).await.is_none() {
        return Err(ErrorCode::NotFound);
    }
    authorize_process_inner(app, id, chat_id, false)
        .await
        .map(|(snapshot, _)| snapshot)
        .map_err(|error| match error.status_code {
            StatusCode::NOT_FOUND => ErrorCode::NotFound,
            _ => ErrorCode::Unauthorized,
        })
}

pub(crate) async fn start(app: &AppState) {
    let registry = &app.runtime.exec_registry;
    let mut revisions = registry.subscribe_revision();
    let mut workspaces = app.chat.workspace_changed_tx.subscribe();
    let mut projects = app.chat.sessions.1.activity.subscribe_projects();
    let mut interests = app.gcx.event_bus.interest_changes();
    let key = super::project_key(&app.gcx, Topic::ExecList);
    let mut roots = list_scopes(app, None).await;
    let hub = &app.gcx.event_bus;
    match &roots {
        Some(roots) => {
            replace(hub, &key, &list_payload(registry, None, roots).await);
        }
        None => absent(hub, &key),
    }
    let owned = app.clone();
    super::device::track(tokio::spawn(async move {
        let hub = &owned.gcx.event_bus;
        let registry = &owned.runtime.exec_registry;
        while !owned.gcx.shutdown_flag.load(Ordering::Relaxed) {
            let scope_changed = tokio::select! {
                result = workspaces.recv() => {
                    if matches!(result, Err(RecvError::Closed)) { break; }
                    true
                },
                result = projects.changed() => {
                    if result.is_err() { break; }
                    true
                },
                result = revisions.changed() => {
                    if result.is_err() { break; }
                    false
                },
                result = interests.changed() => {
                    if result.is_err() { break; }
                    continue;
                },
            };
            if owned.gcx.shutdown_flag.load(Ordering::Relaxed) {
                break;
            }
            if scope_changed {
                roots = list_scopes(&owned, None).await;
            }
            match &roots {
                Some(roots) => {
                    replace(hub, &key, &list_payload(registry, None, roots).await);
                }
                None if scope_changed => absent(hub, &key),
                None => {}
            }
        }
        hub.forget(Partition::Project, &key);
    }));
    super::device::track(tokio::spawn(supervise(app.clone())));
}

async fn supervise(app: AppState) {
    let hub = &app.gcx.event_bus;
    let mut interests = hub.interest_changes();
    let head = super::project_key(&app.gcx, Topic::ExecList);
    let mut tasks: BTreeMap<TopicKey, JoinHandle<()>> = BTreeMap::new();
    while !app.gcx.shutdown_flag.load(Ordering::Relaxed) {
        let desired: BTreeSet<_> = hub
            .interests()
            .into_iter()
            .filter_map(|(p, key)| {
                (p == Partition::Project
                    && key != head
                    && matches!(key.topic, Topic::ExecList | Topic::ExecProcess))
                .then_some(key)
            })
            .collect();
        tasks.retain(|key, task| {
            if desired.contains(key) {
                return true;
            }
            task.abort();
            hub.forget(Partition::Project, key);
            false
        });
        for key in desired {
            tasks
                .entry(key.clone())
                .or_insert_with(|| tokio::spawn(forward(app.clone(), key)));
        }
        if interests.changed().await.is_err() {
            break;
        }
    }
    for (key, task) in tasks {
        task.abort();
        hub.forget(Partition::Project, &key);
    }
}

async fn forward(app: AppState, key: TopicKey) {
    let Scope::Project {
        chat_id,
        resource_id,
        variant,
        ..
    } = &key.scope
    else {
        return;
    };
    let hub = &app.gcx.event_bus;
    let registry = &app.runtime.exec_registry;
    let mut interests = hub.interest_changes();
    let mut revisions = registry.subscribe_revision();
    let mut workspaces = app.chat.workspace_changed_tx.subscribe();
    let mut projects = app.chat.sessions.1.activity.subscribe_projects();
    let mut trajectories = app.chat.trajectory_events_tx.subscribe();
    let id = resource_id.clone().map(ExecProcessId);
    let mut output = id.as_ref().map(|_| registry.subscribe_output());
    let mut chat_open = chat_id.is_none();
    let mut process = None;
    let mut scopes = None;
    let mut scope_changed = true;
    let mut registry_changed = true;
    let mut output_changed = false;
    let mut list_unavailable = false;
    let mut process_error = None;

    while !app.gcx.shutdown_flag.load(Ordering::Relaxed) {
        let checkpoint = hub.needs_checkpoint(&Partition::Project, &key);
        if let Some(chat_id) = chat_id
            .as_deref()
            .filter(|_| scope_changed || registry_changed || output_changed || checkpoint)
        {
            let was_open = chat_open;
            chat_open = exec_chat_open(&app, chat_id).await;
            scope_changed |= chat_open != was_open;
            if !chat_open {
                if process_error != Some(ErrorCode::NotFound) || checkpoint {
                    hub.topic_error(&key, ErrorCode::NotFound);
                    forget(hub, &key);
                }
                process = None;
                scopes = None;
                process_error = Some(ErrorCode::NotFound);
                list_unavailable = true;
                scope_changed = false;
            }
        }
        if let Some(id) = &id {
            if chat_open && (scope_changed || (checkpoint && process_error.is_some())) {
                match process_access(&app, id, chat_id.as_deref()).await {
                    Ok(snapshot) => {
                        if process
                            .as_ref()
                            .is_some_and(|state: &ProcessProjection| !state.matches(&snapshot))
                        {
                            process = None;
                            hub.forget(Partition::Project, &key);
                        }
                        if process.is_none() {
                            process = Some(
                                ProcessProjection::new(
                                    snapshot,
                                    variant.as_deref() == Some("raw"),
                                    registry,
                                )
                                .await,
                            );
                        }
                        process_error = None;
                    }
                    Err(error) => {
                        if process_error != Some(error) || checkpoint {
                            hub.topic_error(&key, error);
                        }
                        process = None;
                        process_error = Some(error);
                        forget(hub, &key);
                    }
                }
            }
            if let Some(state) = &mut process {
                if registry_changed || output_changed || checkpoint || scope_changed {
                    if let Some(snapshot) = registry.get(id).await.filter(|s| state.matches(s)) {
                        if !state.published || checkpoint {
                            state.published = replace(hub, &key, &state.payload);
                        }
                        if registry_changed || output_changed || scope_changed {
                            state
                                .drain(registry, id, hub, &key, &app.gcx.shutdown_flag)
                                .await;
                            if registry.get(id).await.is_some_and(|s| state.matches(&s)) {
                                state.status(&snapshot, hub, &key);
                            }
                        }
                    } else {
                        process = None;
                        process_error = Some(ErrorCode::NotFound);
                        hub.topic_error(&key, ErrorCode::NotFound);
                        forget(hub, &key);
                    }
                }
            }
        } else {
            if (scope_changed || checkpoint) && chat_open {
                scopes = list_scopes(&app, chat_id.as_deref()).await;
                process_error = None;
            }
            if let Some(roots) = &scopes {
                if scope_changed || registry_changed || checkpoint {
                    let list = list_payload(registry, chat_id.as_deref(), roots).await;
                    replace(hub, &key, &list);
                    list_unavailable = false;
                }
            } else if chat_open && (!list_unavailable || checkpoint) {
                absent(hub, &key);
                list_unavailable = true;
            }
        }
        scope_changed = false;
        registry_changed = false;
        output_changed = false;
        tokio::select! {
            biased;
            changed = interests.changed() => if changed.is_err() { break; },
            changed = projects.changed() => {
                if changed.is_err() { break; }
                scope_changed = true;
            },
            changed = workspaces.recv() => {
                if matches!(changed, Err(RecvError::Closed)) { break; }
                scope_changed = true;
            },
            changed = trajectories.recv(), if chat_id.is_some() => match changed {
                Ok(event) if chat_id.as_deref() == Some(event.id.as_str()) => scope_changed = true,
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => scope_changed = true,
                Err(RecvError::Closed) => break,
            },
            changed = revisions.changed() => {
                if changed.is_err() { break; }
                registry_changed = true;
            },
            received = async { output.as_mut().unwrap().recv().await }, if output.is_some() => match received {
                Ok(chunk) if id.as_ref() == Some(&chunk.process_id) => output_changed = true,
                Ok(_) => continue,
                Err(RecvError::Lagged(_)) => {
                    let rx = output.as_mut().unwrap();
                    *rx = rx.resubscribe();
                    output_changed = true;
                },
                Err(RecvError::Closed) => break,
            },
        }
    }
}

async fn exec_chat_open(app: &AppState, chat_id: &str) -> bool {
    let session = app.chat.sessions.read().await.get(chat_id).cloned();
    match session {
        Some(session) => !session.lock().await.closed_flag.load(Ordering::Acquire),
        None => false,
    }
}

async fn list_scopes(app: &AppState, chat_id: Option<&str>) -> Option<Vec<PathBuf>> {
    let workspace = active_workspace(app).await.ok()?;
    let attached = chat_worktree_workspace(app, &workspace, chat_id, false)
        .await
        .ok()
        .flatten();
    let primary = normalize_workspace_path(&workspace);
    let mut roots = vec![primary.clone()];
    if let Some(root) = attached
        .map(|root| normalize_workspace_path(&root))
        .filter(|root| root != &primary)
    {
        roots.push(root);
    }
    Some(roots)
}

async fn list_payload(
    registry: &ExecRegistry,
    chat_id: Option<&str>,
    roots: &[PathBuf],
) -> ExecListPayload {
    let mut processes: Vec<_> = registry
        .list(ExecProcessFilter {
            chat_id: chat_id.map(str::to_owned),
            ..ExecProcessFilter::default()
        })
        .await
        .into_iter()
        .filter(|snapshot| {
            snapshot
                .meta
                .owner
                .workspace
                .as_ref()
                .is_some_and(|root| roots.contains(root))
        })
        .map(|snapshot| row(&snapshot))
        .collect();
    processes.sort_by(|left, right| {
        (left.created_at_ms, &left.process_id).cmp(&(right.created_at_ms, &right.process_id))
    });
    ExecListPayload {
        processes,
    }
}

fn forget(hub: &Hub, key: &TopicKey) {
    hub.forget(Partition::Project, key);
    hub.finish_remote_checkpoint(&Partition::Project, key);
}

fn absent(hub: &Hub, key: &TopicKey) {
    hub.invalidate(Partition::Project, key.clone(), GapReason::SourceLag);
    hub.finish_remote_checkpoint(&Partition::Project, key);
}

fn replace(hub: &Hub, key: &TopicKey, payload: &impl serde::Serialize) -> bool {
    match hub.replace(Partition::Project, key.clone(), payload) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(?error, topic = ?key.topic, "exec bus snapshot unavailable");
            absent(hub, key);
            false
        }
    }
}

fn row(snapshot: &ExecProcessSnapshot) -> ExecProcessRow {
    let (status, exit_code) = match &snapshot.status {
        ExecStatus::Starting => (ExecProcessStatus::Starting, None),
        ExecStatus::Running => (ExecProcessStatus::Running, None),
        ExecStatus::Exited {
            exit_code,
        } => (ExecProcessStatus::Exited, *exit_code),
        ExecStatus::SandboxLauncherFailed {
            exit_code,
        } => (ExecProcessStatus::SandboxLauncherFailed, Some(*exit_code)),
        ExecStatus::Failed {
            ..
        } => (ExecProcessStatus::Failed, None),
        ExecStatus::Killed => (ExecProcessStatus::Killed, None),
        ExecStatus::TimedOut => (ExecProcessStatus::TimedOut, None),
    };
    ExecProcessRow {
        process_id: snapshot.meta.process_id.as_str().to_owned(),
        status,
        command_preview: snapshot.meta.short_description.clone(),
        created_at_ms: snapshot.meta.created_at_ms,
        tty: snapshot.meta.tty,
        service_name: snapshot.meta.owner.service_name.clone(),
        exit_code,
        ended_at_ms: snapshot.meta.ended_at_ms,
    }
}

fn transcript_chunk(chunk: RegistryChunk) -> ExecOutputChunk {
    ExecOutputChunk {
        seq: chunk.seq,
        stream: match chunk.stream {
            ExecOutputStream::Stdout => ExecStream::Stdout,
            ExecOutputStream::Stderr => ExecStream::Stderr,
            ExecOutputStream::Combined => ExecStream::Combined,
        },
        text: chunk.text,
        offset: None,
    }
}

fn raw_chunks(mut seq: u64, mut text: &str) -> Vec<ExecOutputChunk> {
    let mut chunks = Vec::new();
    while !text.is_empty() {
        let mut end = text.len().min(DELTA_TEXT_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let next = seq + end as u64;
        chunks.push(ExecOutputChunk {
            seq,
            stream: ExecStream::Combined,
            text: text[..end].to_owned(),
            offset: Some(next),
        });
        text = &text[end..];
        seq = next;
    }
    chunks
}

fn transcript_tail_len(sizes: impl Iterator<Item = usize>) -> usize {
    let mut bytes = 0;
    sizes
        .take(TRANSCRIPT_TAIL_CHUNKS)
        .take_while(|size| {
            let first = bytes == 0;
            bytes += size;
            first || bytes <= TRANSCRIPT_TAIL_BYTES
        })
        .count()
}

async fn output_tail(
    registry: &ExecRegistry,
    id: &ExecProcessId,
    mode: ExecOutputMode,
) -> ExecOutputPayload {
    let (chunks, next, truncated) = match mode {
        ExecOutputMode::Raw => match registry.read_raw_since(id, 0, Some(RAW_TAIL_BYTES)).await {
            Some(raw) => (
                raw_chunks(raw.start_offset, &raw.text),
                raw.new_offset,
                raw.start_offset != 0,
            ),
            None => (Vec::new(), 0, false),
        },
        ExecOutputMode::Transcript => {
            let read = registry.read(id, 0, None).await;
            let omitted = read.chunks.len().saturating_sub(transcript_tail_len(
                read.chunks.iter().rev().map(|chunk| chunk.text.len()),
            ));
            (
                read.chunks
                    .into_iter()
                    .skip(omitted)
                    .map(transcript_chunk)
                    .collect(),
                read.latest_seq,
                omitted != 0 || read.is_truncated,
            )
        }
    };
    let start = chunks.first().map_or(next, |chunk| chunk.seq);
    ExecOutputPayload {
        mode,
        start,
        next,
        chunks,
        truncated,
    }
}

struct ProcessProjection {
    source: ExecProcessSnapshot,
    payload: ExecProcessPayload,
    published: bool,
}

impl ProcessProjection {
    async fn new(source: ExecProcessSnapshot, raw: bool, registry: &ExecRegistry) -> Self {
        let mode = if raw && source.meta.tty {
            ExecOutputMode::Raw
        } else {
            ExecOutputMode::Transcript
        };
        let output = output_tail(registry, &source.meta.process_id, mode).await;
        let process = ExecProcessDetails {
            row: row(&source),
            command: source.meta.command.clone(),
        };
        Self {
            source,
            payload: ExecProcessPayload {
                process,
                output,
            },
            published: false,
        }
    }

    fn matches(&self, current: &ExecProcessSnapshot) -> bool {
        let source = &self.source.meta;
        let current = &current.meta;
        source.created_at_ms == current.created_at_ms
            && source.owner == current.owner
            && source.command == current.command
            && source.tty == current.tty
    }

    fn delta(&mut self, hub: &Hub, key: &TopicKey, delta: &ExecProcessDelta) -> bool {
        if self.published
            && hub
                .publish_delta(Partition::Project, key.clone(), delta)
                .is_ok()
        {
            return true;
        }
        self.published = replace(hub, key, &self.payload);
        self.published
            && hub
                .publish_delta(Partition::Project, key.clone(), delta)
                .is_ok()
    }

    fn status(&mut self, snapshot: &ExecProcessSnapshot, hub: &Hub, key: &TopicKey) {
        let row = row(snapshot);
        if self.payload.process.row != row {
            let published = self.delta(
                hub,
                key,
                &ExecProcessDelta::Status {
                    process: row.clone(),
                },
            );
            self.payload.process.row = row;
            if !published {
                self.published = replace(hub, key, &self.payload);
            }
        }
    }

    fn append(&mut self, chunks: Vec<ExecOutputChunk>, next: u64, hub: &Hub, key: &TopicKey) {
        let delta = ExecProcessDelta::Output {
            chunks,
            next,
        };
        let published = self.delta(hub, key, &delta);
        let ExecProcessDelta::Output {
            chunks, ..
        } = delta
        else {
            unreachable!()
        };
        let output = &mut self.payload.output;
        for chunk in chunks {
            if output.mode == ExecOutputMode::Raw {
                if let Some(last) = output.chunks.last_mut().filter(|last| {
                    last.offset == Some(chunk.seq)
                        && last.text.len() + chunk.text.len() <= DELTA_TEXT_BYTES
                }) {
                    last.text.push_str(&chunk.text);
                    last.offset = chunk.offset;
                    continue;
                }
            }
            output.chunks.push(chunk);
        }
        output.next = next;
        let keep_from = match output.mode {
            ExecOutputMode::Raw => {
                let start = next.saturating_sub(RAW_TAIL_BYTES as u64);
                let first = output
                    .chunks
                    .partition_point(|chunk| chunk.offset.is_some_and(|offset| offset <= start));
                if let Some(chunk) = output
                    .chunks
                    .get_mut(first)
                    .filter(|chunk| chunk.seq < start)
                {
                    let mut skip = (start - chunk.seq) as usize;
                    while !chunk.text.is_char_boundary(skip) {
                        skip += 1;
                    }
                    chunk.text.drain(..skip);
                    chunk.seq += skip as u64;
                    output.truncated = true;
                }
                first
            }
            ExecOutputMode::Transcript => output.chunks.len().saturating_sub(transcript_tail_len(
                output.chunks.iter().rev().map(|chunk| chunk.text.len()),
            )),
        };
        if keep_from != 0 {
            output.chunks.drain(..keep_from);
            output.truncated = true;
        }
        output.start = output.chunks.first().map_or(next, |chunk| chunk.seq);
        if !published {
            self.published = replace(hub, key, &self.payload);
        }
    }

    async fn drain(
        &mut self,
        registry: &ExecRegistry,
        id: &ExecProcessId,
        hub: &Hub,
        key: &TopicKey,
        shutdown: &std::sync::atomic::AtomicBool,
    ) {
        let mut next = self.payload.output.next;
        match self.payload.output.mode {
            ExecOutputMode::Raw => {
                let Some(raw) = registry.read_raw_since(id, next, None).await else {
                    return;
                };
                if !registry.get(id).await.is_some_and(|s| self.matches(&s)) {
                    return;
                }
                for chunk in raw_chunks(raw.start_offset, &raw.text) {
                    let after = chunk.offset.unwrap();
                    self.append(vec![chunk], after, hub, key);
                }
            }
            ExecOutputMode::Transcript => {
                while !shutdown.load(Ordering::Relaxed) {
                    let read = registry.read(id, next, Some(DELTA_CHUNKS)).await;
                    if !registry.get(id).await.is_some_and(|s| self.matches(&s)) {
                        return;
                    }
                    if read.chunks.first().is_some_and(|c| c.seq > next) {
                        self.payload.output =
                            output_tail(registry, id, ExecOutputMode::Transcript).await;
                        if !registry.get(id).await.is_some_and(|s| self.matches(&s)) {
                            return;
                        }
                        hub.invalidate(
                            Partition::Project,
                            key.clone(),
                            GapReason::RetentionBoundary,
                        );
                        self.published = replace(hub, key, &self.payload);
                        return;
                    }
                    let mut batch = Vec::new();
                    let mut bytes = 0usize;
                    for chunk in read.chunks.into_iter().map(transcript_chunk) {
                        if bytes + chunk.text.len() > DELTA_TEXT_BYTES && !batch.is_empty() {
                            self.append(std::mem::take(&mut batch), chunk.seq, hub, key);
                            bytes = 0;
                        }
                        bytes += chunk.text.len();
                        batch.push(chunk);
                    }
                    if !batch.is_empty() {
                        self.append(batch, read.next_seq, hub, key);
                    }
                    next = read.next_seq;
                    if next >= read.latest_seq || read.next_seq == read.since_seq {
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{ExecMode, ExecProcessMeta};
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, ControlRequest, DataEnvelope, DataType, Interest,
        WireRecord,
    };
    use serde_json::Value;
    use std::time::Duration;

    async fn test_app() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        (dir, AppState::from_gcx(gcx).await)
    }

    async fn subscribe(app: &AppState, keys: &[TopicKey]) -> super::super::hub::Connection {
        let hub = &app.gcx.event_bus;
        let principal = super::super::hub::Principal::new("exec-tests".into());
        let mut conn = hub
            .open(principal.clone(), super::super::identity(&app.gcx))
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = conn.next().await
        else {
            panic!("expected hello");
        };
        for key in keys {
            admit(app, key).await.unwrap();
        }
        hub.commit_with_fresh_snapshots(
            &principal,
            ControlRequest {
                connection_id: hello.connection_id,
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
            },
            |_| Ok(Partition::Project),
            |key| {
                key.topic == Topic::ExecProcess
                    || matches!(
                        &key.scope,
                        Scope::Project {
                            chat_id: Some(_),
                            ..
                        }
                    )
            },
        )
        .unwrap();
        conn
    }

    async fn next(conn: &mut super::super::hub::Connection) -> DataEnvelope {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let WireRecord::Data(frame) = conn.next().await.expect("feed should stay open") {
                    return frame;
                }
            }
        })
        .await
        .expect("data frame")
    }

    fn process_key(app: &AppState, process: &ExecProcessSnapshot, mode: &str) -> TopicKey {
        TopicKey {
            topic: Topic::ExecProcess,
            scope: Scope::Project {
                project_id: super::super::project_id(&app.gcx).into(),
                chat_id: None,
                resource_id: Some(process.meta.process_id.as_str().into()),
                variant: Some(mode.into()),
            },
        }
    }

    async fn register(app: &AppState, root: &std::path::Path, tty: bool) -> ExecProcessSnapshot {
        app.runtime
            .exec_registry
            .register(
                ExecProcessMeta::new(ExecMode::Background, "printf test".into())
                    .with_workspace(root.to_path_buf())
                    .with_tty(tty),
                512 * 1024,
            )
            .await
    }

    #[tokio::test]
    async fn exec_topics_snapshot_output_and_exit_in_both_modes() {
        let (dir, app) = test_app().await;
        let process = register(&app, dir.path(), true).await;
        let id = &process.meta.process_id;
        let registry = &app.runtime.exec_registry;
        registry.mark_started(id).await.unwrap();
        registry
            .append_output_with_raw(
                id,
                ExecOutputStream::Combined,
                "first\n".into(),
                "first\r\n",
            )
            .await
            .unwrap();
        let keys = [
            process_key(&app, &process, "raw"),
            process_key(&app, &process, "transcript"),
        ];
        start(&app).await;
        let mut conn = subscribe(&app, &keys).await;
        let mut modes = BTreeSet::new();
        for _ in 0..2 {
            let frame = next(&mut conn).await;
            assert_eq!(frame.data_type, DataType::Snapshot);
            let snapshot: ExecProcessPayload = serde_json::from_value(frame.payload).unwrap();
            assert_eq!(snapshot.process.row.status, ExecProcessStatus::Running);
            assert_eq!(snapshot.process.command, "printf test");
            let raw = snapshot.output.mode == ExecOutputMode::Raw;
            assert!(modes.insert(raw));
            assert_eq!(snapshot.output.start, 0);
            assert_eq!(snapshot.output.next, if raw { 7 } else { 1 });
            let chunk = &snapshot.output.chunks[0];
            assert_eq!(chunk.text, if raw { "first\r\n" } else { "first\n" });
            assert_eq!(chunk.offset, raw.then_some(7));
        }
        registry
            .append_output_with_raw(id, ExecOutputStream::Combined, "é\n".into(), "é\r\n")
            .await
            .unwrap();
        registry.mark_exited(id, Some(3)).await.unwrap();
        let mut saw_output = BTreeSet::new();
        let mut saw_status = BTreeSet::new();
        for _ in 0..4 {
            let frame = next(&mut conn).await;
            assert_eq!(frame.data_type, DataType::Delta);
            let Scope::Project {
                variant, ..
            } = frame.scope
            else {
                panic!("expected project");
            };
            let raw = variant.as_deref() == Some("raw");
            match serde_json::from_value(frame.payload).unwrap() {
                ExecProcessDelta::Output {
                    chunks,
                    next,
                } => {
                    assert!(saw_output.insert(raw));
                    assert_eq!(chunks[0].text, if raw { "é\r\n" } else { "é\n" });
                    assert_eq!(chunks[0].seq, if raw { 7 } else { 1 });
                    assert_eq!(chunks[0].offset, raw.then_some(11));
                    assert_eq!(next, if raw { 11 } else { 2 });
                }
                ExecProcessDelta::Status {
                    process,
                } => {
                    assert!(saw_output.contains(&raw), "output must arrive before exit");
                    assert!(saw_status.insert(raw));
                    assert_eq!(process.status, ExecProcessStatus::Exited);
                    assert_eq!(process.exit_code, Some(3));
                    assert!(process.ended_at_ms.unwrap() > 0);
                }
            }
        }
        assert_eq!(saw_status.len(), 2);
        app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        app.gcx.event_bus.close();
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn exec_topics_lagged_recovery_delivers_all_retained_output() {
        let (dir, app) = test_app().await;
        let process = register(&app, dir.path(), true).await;
        let id = &process.meta.process_id;
        let registry = &app.runtime.exec_registry;
        let keys = [
            process_key(&app, &process, "raw"),
            process_key(&app, &process, "transcript"),
        ];
        let other = register(&app, dir.path(), false).await;
        start(&app).await;
        let mut conn = subscribe(&app, &keys).await;
        let mut output = registry.subscribe_output();
        for _ in 0..2 {
            assert_eq!(next(&mut conn).await.data_type, DataType::Snapshot);
        }
        let expected = 100;
        let burst = async {
            for _ in 0..expected {
                registry
                    .append_output(id, ExecOutputStream::Combined, "é".into())
                    .await
                    .unwrap();
            }
            for _ in 0..4200 {
                registry
                    .append_output(&other.meta.process_id, ExecOutputStream::Stdout, "x".into())
                    .await
                    .unwrap();
            }
        };
        tokio::task::unconstrained(burst).await;
        assert!(matches!(output.recv().await, Err(RecvError::Lagged(_))));
        let mut offsets = [0u64, 0u64];
        let mut text = [String::new(), String::new()];
        while offsets != [expected * 2, expected] {
            let frame = next(&mut conn).await;
            assert_eq!(frame.data_type, DataType::Delta);
            let i = usize::from(frame.scope == keys[1].scope);
            let ExecProcessDelta::Output {
                chunks,
                next,
            } = serde_json::from_value(frame.payload).unwrap()
            else {
                panic!("expected output");
            };
            for chunk in chunks {
                assert_eq!(chunk.seq, offsets[i]);
                text[i].push_str(&chunk.text);
                offsets[i] = chunk.offset.unwrap_or(chunk.seq + 1);
            }
            assert_eq!(offsets[i], next);
        }
        assert_eq!(
            text,
            ["é".repeat(expected as usize), "é".repeat(expected as usize)]
        );
        app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        app.gcx.event_bus.close();
    }

    #[tokio::test(start_paused = true)]
    async fn exec_topics_idle_subscription_does_not_publish_again() {
        let (dir, app) = test_app().await;
        let process = register(&app, dir.path(), false).await;
        let key = process_key(&app, &process, "transcript");
        let list = super::super::project_key(&app.gcx, Topic::ExecList);
        start(&app).await;
        let mut conn = subscribe(&app, &[key.clone(), list.clone()]).await;
        for _ in 0..2 {
            assert_eq!(next(&mut conn).await.data_type, DataType::Snapshot);
        }
        let registry = &app.runtime.exec_registry;
        let mut revisions = registry.subscribe_revision();
        revisions.borrow_and_update();
        let hub = &app.gcx.event_bus;
        let before = [
            hub.cursor(&Partition::Project, &key),
            hub.cursor(&Partition::Project, &list),
        ];
        tokio::time::advance(Duration::from_secs(300)).await;
        tokio::task::yield_now().await;
        assert!(!revisions.has_changed().unwrap());
        assert_eq!(
            before,
            [
                hub.cursor(&Partition::Project, &key),
                hub.cursor(&Partition::Project, &list)
            ]
        );
        assert!(matches!(
            conn.next().await,
            Some(WireRecord::Control(ControlEnvelope {
                record: ControlRecord::Heartbeat(_),
                ..
            }))
        ));
        app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        hub.close();
        tokio::time::timeout(Duration::from_secs(1), async {
            while hub.cursor(&Partition::Project, &key).is_some()
                || hub.cursor(&Partition::Project, &list).is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(hub.cursor(&Partition::Project, &key), None);
        assert_eq!(hub.cursor(&Partition::Project, &list), None);
    }

    #[tokio::test]
    async fn exec_topics_no_workspace_is_unavailable_and_recovers_on_change() {
        let (dir, app) = test_app().await;
        app.gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clear();
        let list = super::super::project_key(&app.gcx, Topic::ExecList);
        start(&app).await;
        let mut conn = subscribe(&app, &[list]).await;
        let frame = next(&mut conn).await;
        assert_eq!(frame.data_type, DataType::Unavailable);
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        app.chat.workspace_changed_tx.send(()).unwrap();
        let snapshot = next(&mut conn).await;
        assert_eq!(snapshot.data_type, DataType::Snapshot);
        assert_eq!(snapshot.payload["processes"], Value::Array(Vec::new()));
        app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        app.gcx.event_bus.close();
        tokio::task::yield_now().await;
    }
    #[tokio::test]
    async fn exec_topics_active_file_change_switches_workspace_roster() {
        let (dir, app) = test_app().await;
        let other = tempfile::tempdir().unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![dir.path().to_path_buf(), other.path().to_path_buf()];
        crate::files_in_workspace::set_active_file_path(&app.gcx, dir.path().join("one.txt")).await;
        let first = register(&app, dir.path(), false).await;
        let second = register(&app, other.path(), false).await;
        let list = super::super::project_key(&app.gcx, Topic::ExecList);
        start(&app).await;
        let mut conn = subscribe(&app, &[list]).await;
        for (i, expected) in [first, second].into_iter().enumerate() {
            if i != 0 {
                crate::files_in_workspace::set_active_file_path(
                    &app.gcx,
                    other.path().join("two.txt"),
                )
                .await;
            }
            let frame = next(&mut conn).await;
            assert_eq!(frame.data_type, DataType::Snapshot);
            let list: ExecListPayload = serde_json::from_value(frame.payload).unwrap();
            assert_eq!(list.processes, [row(&expected)]);
        }
        app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        app.gcx.event_bus.close();
        tokio::task::yield_now().await;
    }
    #[tokio::test]
    async fn exec_topics_live_removal_and_chat_close_forget_process_output() {
        let (dir, app) = test_app().await;
        let registry = &app.runtime.exec_registry;
        let owner = "chat-exec";
        let mut chat = crate::chat::types::ChatSession::new(owner.into());
        chat.work_project_root = Some(normalize_workspace_path(dir.path()));
        let chat = std::sync::Arc::new(tokio::sync::Mutex::new(chat));
        app.chat
            .sessions
            .write()
            .await
            .insert(owner.into(), chat.clone());
        let owned = registry
            .register(
                ExecProcessMeta::new(ExecMode::Background, "printf owned".into())
                    .with_workspace(dir.path().to_path_buf())
                    .with_chat_id(owner),
                1024,
            )
            .await;
        let process = register(&app, dir.path(), false).await;
        let removed = process_key(&app, &process, "transcript");
        let mut closed = process_key(&app, &owned, "transcript");
        if let Scope::Project {
            chat_id, ..
        } = &mut closed.scope
        {
            *chat_id = Some(owner.into());
        }
        start(&app).await;
        let mut conn = subscribe(&app, &[removed.clone(), closed.clone()]).await;
        for _ in 0..2 {
            assert_eq!(next(&mut conn).await.data_type, DataType::Snapshot);
        }
        let hub = &app.gcx.event_bus;
        chat.lock().await.close_event_channel();
        registry
            .remove(&process.meta.process_id)
            .await
            .unwrap()
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut errors = BTreeSet::new();
            let mut unavailable = BTreeSet::new();
            while errors.len() < 2 || unavailable.len() < 2 {
                match conn.next().await.unwrap() {
                    WireRecord::Control(ControlEnvelope {
                        record: ControlRecord::TopicError(error),
                        ..
                    }) => {
                        assert_eq!(error.code, ErrorCode::NotFound);
                        errors.insert(error.scope);
                    }
                    WireRecord::Data(frame) if frame.data_type == DataType::Unavailable => {
                        unavailable.insert(frame.scope);
                    }
                    _ => {}
                }
            }
            (errors, unavailable)
        })
        .await
        .expect("removal and session closure should invalidate both topic cuts");
        assert_eq!(received.0, received.1);
        assert_eq!(hub.cursor(&Partition::Project, &removed), None);
        assert_eq!(hub.cursor(&Partition::Project, &closed), None);
        app.gcx.shutdown_flag.store(true, Ordering::Relaxed);
        hub.close();
    }
}
