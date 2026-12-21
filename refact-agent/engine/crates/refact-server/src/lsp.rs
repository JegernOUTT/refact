use std::fmt::Display;
use std::sync::atomic::Ordering;
use std::path::PathBuf;
use std::sync::Arc;
use std::io::Write;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};
use tower_lsp::jsonrpc::{Error, ErrorCode, Result};
use tower_lsp::lsp_types::*;
use tower_lsp::{ClientSocket, LanguageServer, LspService};
use tracing::{error, info};

use crate::files_in_workspace;
use crate::files_in_workspace::{on_did_change, on_did_delete};
use crate::global_context::{CommandLine, GlobalContext};
// moved to crate::workspace_roots
pub use crate::workspace_roots::{
    add_workspace_root_to_set, apply_workspace_root_changes, canonical_workspace_roots,
    remove_workspace_root_from_set, workspace_roots_changed,
};

const VERSION: &str = crate::version::VERSION;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LspTransport {
    Tcp,
    Stdio,
}

pub struct LspBackend {
    pub gcx: Arc<GlobalContext>,
    pub client: tower_lsp::Client,
    transport: LspTransport,
}

struct LspTcpClientGuard {
    gcx: Arc<GlobalContext>,
}

impl LspTcpClientGuard {
    fn new(gcx: Arc<GlobalContext>) -> Self {
        gcx.lsp_tcp_client_count.fetch_add(1, Ordering::SeqCst);
        crate::daemon_link::worker_activity_changed();
        Self {
            gcx,
        }
    }
}

impl Drop for LspTcpClientGuard {
    fn drop(&mut self) {
        self.gcx.lsp_tcp_client_count.fetch_sub(1, Ordering::SeqCst);
        crate::daemon_link::worker_activity_changed();
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ChangeActiveFile {
    pub uri: Url,
}

fn internal_error<E: Display>(err: E) -> Error {
    let err_msg = err.to_string();
    error!(err_msg);
    Error {
        code: ErrorCode::InternalError,
        message: err_msg.into(),
        data: None,
    }
}

fn invalid_params<E: Display>(err: E) -> Error {
    let err_msg = err.to_string();
    Error {
        code: ErrorCode::InvalidParams,
        message: err_msg.into(),
        data: None,
    }
}

async fn notify_workspace_changed(gcx: &Arc<GlobalContext>) {
    let tx = gcx.workspace_changed_tx.clone();
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
}

fn workspace_lease_root(gcx: &Arc<GlobalContext>, root: &PathBuf) -> PathBuf {
    crate::host::lock::normalize_workspace_roots(
        gcx.cache_dir.as_path(),
        std::slice::from_ref(root),
    )
    .into_iter()
    .next()
    .unwrap_or_else(|| root.clone())
}

/// Why a workspace root could not be served, in terms a user can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceRootRejection {
    /// Another engine already holds the exclusive lease for this root.
    Busy { holder: String },
    /// The lease itself could not be taken (permissions, full disk, ...).
    LeaseUnavailable { error: String },
    /// A managed checkout spelling cannot enroll an ordinary project.
    InvalidPrivacyRoot { error: String },
}

/// A workspace root the engine refused to serve, kept so the caller can tell the LSP client
/// instead of only writing a line into the engine log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RejectedWorkspaceRoot {
    pub root: PathBuf,
    pub reason: WorkspaceRootRejection,
}

impl RejectedWorkspaceRoot {
    /// User-facing text for `window/showMessage`.
    ///
    /// Deliberately free of the engine-lock cache path: the folder and the holder's pid/port are
    /// the parts a user can act on, the lease file name is a sha256 nobody can use. The holder is
    /// best-effort and legitimately reads as "unknown holder" when the lease file is unreadable.
    pub fn client_message(&self) -> String {
        match &self.reason {
            WorkspaceRootRejection::Busy {
                holder,
            } => format!(
                "Refact: another Refact engine ({holder}) already serves the workspace folder {}. \
                 This window will not index that folder, so chat context for it \
                 stay unavailable. Close the other editor window on this project, or start the \
                 engine with --allow-shared-workspace to serve it anyway.",
                self.root.display()
            ),
            WorkspaceRootRejection::LeaseUnavailable {
                error,
            } => format!(
                "Refact: could not take the workspace lease for the folder {} ({error}). This \
                 window will not index that folder, so chat context for it stay \
                 unavailable.",
                self.root.display()
            ),
            WorkspaceRootRejection::InvalidPrivacyRoot {
                error,
            } => format!("Refact: {error}"),
        }
    }
}

/// Result of trying to take the per-workspace leases for a set of roots.
///
/// A rejected root is *not* served — the lease semantics are unchanged — but it is returned here
/// rather than silently dropped, so the caller can surface it to the editor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceLeaseOutcome {
    pub accepted: Vec<PathBuf>,
    pub rejected: Vec<RejectedWorkspaceRoot>,
    newly_acquired: Vec<PathBuf>,
}

pub(crate) async fn acquire_workspace_leases(
    gcx: &Arc<GlobalContext>,
    roots: &[PathBuf],
) -> WorkspaceLeaseOutcome {
    let gcx = gcx.clone();
    let roots = roots.to_vec();
    tokio::task::spawn_blocking(move || acquire_workspace_leases_blocking(&gcx, &roots))
        .await
        .expect("workspace lease acquisition task panicked")
}

fn acquire_workspace_leases_blocking(
    gcx: &Arc<GlobalContext>,
    roots: &[PathBuf],
) -> WorkspaceLeaseOutcome {
    let mut leases = gcx.workspace_leases.lock().unwrap();
    let mut info = crate::workspace_lease_info_for(&gcx.cmdline);
    info.http_port = gcx.local_http_port();
    let mut outcome = WorkspaceLeaseOutcome::default();
    for root in roots {
        let key = workspace_lease_root(gcx, root);
        if leases.holds(&key) {
            outcome.accepted.push(root.clone());
            continue;
        }
        match crate::host::lock::try_acquire_workspace_lease(&key, &info) {
            Ok(lease) => {
                leases.insert(lease);
                outcome.newly_acquired.push(key);
                outcome.accepted.push(root.clone());
            }
            Err(error) if gcx.cmdline.allow_shared_workspace => {
                tracing::warn!(
                    "{error}; serving it anyway because --allow-shared-workspace is set"
                );
                outcome.accepted.push(root.clone());
            }
            Err(error) => {
                tracing::error!("{error}; refusing to serve this workspace folder");
                let reason = match &error {
                    crate::host::lock::WorkspaceLeaseError::Busy(conflict) => {
                        WorkspaceRootRejection::Busy {
                            holder: conflict.holder_description(),
                        }
                    }
                    crate::host::lock::WorkspaceLeaseError::Io {
                        error, ..
                    } => WorkspaceRootRejection::LeaseUnavailable {
                        error: error.to_string(),
                    },
                };
                outcome.rejected.push(RejectedWorkspaceRoot {
                    root: root.clone(),
                    reason,
                });
            }
        }
    }
    outcome
}

fn release_added_workspace_leases(gcx: &GlobalContext, keys: &[PathBuf]) {
    let mut leases = gcx.workspace_leases.lock().unwrap();
    for key in keys {
        if leases.release(key) {
            info!("released workspace lease for {}", key.display());
        }
    }
}

pub(crate) fn release_workspace_leases(gcx: &Arc<GlobalContext>, roots: &[PathBuf]) {
    let mut leases = gcx.workspace_leases.lock().unwrap();
    for root in roots {
        let key = workspace_lease_root(gcx, root);
        if leases.release(&key) {
            info!("released workspace lease for {}", key.display());
        }
    }
}

pub(crate) fn canonical_path_from_file_uri(uri: &Url) -> Option<PathBuf> {
    uri.to_file_path()
        .ok()
        .map(|path| crate::files_correction::canonical_path(path.to_string_lossy().into_owned()))
}

fn canonical_path_from_file_uri_required(uri: &Url, field: &str) -> Result<PathBuf> {
    canonical_path_from_file_uri(uri)
        .ok_or_else(|| invalid_params(format!("{field} must be a file URI: {uri}")))
}

fn canonical_path_from_file_uri_for_notification(handler: &str, uri: &Url) -> Option<PathBuf> {
    let path = canonical_path_from_file_uri(uri);
    if path.is_none() {
        info!("{handler} ignored non-file URI {uri}");
    }
    path
}

#[derive(Debug, Deserialize, Serialize, Default)]
pub struct SuccessRes {
    pub success: bool,
}

impl LspBackend {
    fn admit_workspace_roots(
        &self,
        submitted: Vec<PathBuf>,
    ) -> (Vec<PathBuf>, Vec<RejectedWorkspaceRoot>) {
        let mut accepted = Vec::new();
        let mut rejected = Vec::new();
        for root in submitted {
            match crate::privacy::resolve_submitted_workspace_root(&self.gcx.cache_dir, &root) {
                Ok(path) => accepted.push(path),
                Err(error) => rejected.push(RejectedWorkspaceRoot {
                    root,
                    reason: WorkspaceRootRejection::InvalidPrivacyRoot {
                        error,
                    },
                }),
            }
        }
        (accepted, rejected)
    }

    pub async fn set_active_document(&self, params: ChangeActiveFile) -> Result<SuccessRes> {
        let path = canonical_path_from_file_uri_required(&params.uri, "uri")?;
        info!(
            "ACTIVE_DOC {:?}",
            crate::nicer_logs::last_n_chars(&path.to_string_lossy().to_string(), 30)
        );
        crate::files_in_workspace::set_active_file_path(&self.gcx, path).await;
        Ok(SuccessRes {
            success: true,
        })
    }

    /// Tells the editor about every workspace folder this engine refused to serve.
    ///
    /// `window/showMessage` at WARNING level, one message per rejected root, because the folder is
    /// the actionable unit: a user with three roots and one busy root needs to know *which* one is
    /// unserved. A `window/logMessage` copy goes along so the client's output panel keeps a record
    /// even if the popup is dismissed.
    async fn report_rejected_workspace_roots(&self, rejected: &[RejectedWorkspaceRoot]) {
        for rejection in rejected {
            let message = rejection.client_message();
            self.client
                .show_message(MessageType::WARNING, message.clone())
                .await;
            self.client.log_message(MessageType::WARNING, message).await;
        }
    }

    async fn wait_for_http_listener(&self) -> Result<()> {
        if !crate::http::requested(&self.gcx.cmdline) {
            return Ok(());
        }
        let mut listening = self.gcx.http_listening.subscribe();
        let became_ready =
            tokio::time::timeout(Duration::from_secs(3), listening.wait_for(|ready| *ready))
                .await
                .is_ok_and(|result| result.is_ok());
        if became_ready {
            Ok(())
        } else {
            Err(internal_error("HTTP listener did not become ready"))
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for LspBackend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        info!("LSP client_info {:?}", params.client_info);

        let mut folders: Vec<PathBuf> = Vec::new();

        if let Some(workspace_folders) = &params.workspace_folders {
            folders = workspace_folders
                .iter()
                .filter_map(|x| x.uri.to_file_path().ok())
                .collect();
        }

        if folders.is_empty() {
            if let Some(root_uri) = &params.root_uri {
                if let Ok(root_path) = root_uri.to_file_path() {
                    folders.push(root_path);
                }
            } else {
                #[allow(deprecated)]
                if let Some(root_path) = &params.root_path {
                    folders.push(PathBuf::from(root_path));
                }
            }
        }
        let (folders, rejected) = self.admit_workspace_roots(folders);
        self.report_rejected_workspace_roots(&rejected).await;
        let lease_change = self.gcx.lsp_workspace_lease_changes.lock().await;
        let lease_outcome =
            acquire_workspace_leases(&self.gcx, &canonical_workspace_roots(&folders)).await;
        let folders = canonical_workspace_roots(&lease_outcome.accepted);
        // Deliberately non-fatal: refusing the whole session because one of several folders is
        // busy is worse than serving the rest, and the multi-root case is exactly when this fires.
        // The user still learns about it, which is the part that was missing.
        self.report_rejected_workspace_roots(&lease_outcome.rejected)
            .await;
        // The roots the committed change replaced, not a copy taken before it.
        let replaced = std::sync::Mutex::new(Vec::new());
        let changed = crate::privacy::change_workspace_roots(&self.gcx, |current| {
            if !workspace_roots_changed(current, &folders) {
                return false;
            }
            *replaced.lock().unwrap() = std::mem::replace(current, folders.clone());
            true
        })
        .await
        .map_err(|error| {
            release_added_workspace_leases(&self.gcx, &lease_outcome.newly_acquired);
            tower_lsp::jsonrpc::Error::invalid_params(error)
        })?;
        let dropped = if changed {
            replaced.into_inner().unwrap()
        } else {
            Vec::new()
        }
        .into_iter()
        .filter(|root| !folders.contains(root))
        .collect::<Vec<_>>();
        release_workspace_leases(&self.gcx, &dropped);
        drop(lease_change);
        if changed && !folders.is_empty() {
            crate::recover_collaboration_runs(
                &crate::app_state::AppState::from_gcx(self.gcx.clone()).await,
                "LSP initialize",
            )
            .await;
        }

        if changed {
            let gcx_clone = self.gcx.clone();
            tokio::spawn(async move {
                files_in_workspace::on_workspaces_init(gcx_clone.clone()).await;
                notify_workspace_changed(&gcx_clone).await;
            });
        }

        let file_filter = FileOperationRegistrationOptions {
            filters: vec![FileOperationFilter {
                scheme: None,
                pattern: FileOperationPattern {
                    glob: "**".to_string(),
                    matches: None,
                    options: None,
                },
            }],
        };

        // wait for http server to be ready
        self.wait_for_http_listener().await?;

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "refact".to_owned(),
                version: Some(VERSION.to_owned()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                workspace: Some(WorkspaceServerCapabilities {
                    workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(OneOf::Left(true)),
                    }),
                    file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                        did_create: Some(file_filter.clone()),
                        will_create: Some(file_filter.clone()),
                        did_rename: Some(file_filter.clone()),
                        will_rename: Some(file_filter.clone()),
                        did_delete: Some(file_filter.clone()),
                        will_delete: Some(file_filter.clone()),
                    }),
                }),
                ..Default::default()
            },
        })
    }

    async fn initialized(&self, _params: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "rust LSP received initialized()")
            .await;
        let _ = info!("rust LSP received initialized()");
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let Some(cpath) =
            canonical_path_from_file_uri_for_notification("did_open", &params.text_document.uri)
        else {
            return;
        };
        if cpath.to_string_lossy().contains("keybindings.json") {
            return;
        }
        files_in_workspace::on_did_open(
            self.gcx.clone(),
            &cpath,
            &params.text_document.text,
            &params.text_document.language_id,
        )
        .await
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.client
            .log_message(MessageType::INFO, "{refact-lsp} file closed")
            .await;
        let Some(cpath) =
            canonical_path_from_file_uri_for_notification("did_close", &params.text_document.uri)
        else {
            return;
        };
        files_in_workspace::on_did_close(self.gcx.clone(), &cpath).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let Some(path) =
            canonical_path_from_file_uri_for_notification("did_change", &params.text_document.uri)
        else {
            return;
        };
        let Some(first_change) = params.content_changes.first() else {
            info!("did_change ignored notification with empty content_changes");
            return;
        };
        on_did_change(
            self.gcx.clone(),
            &path,
            &first_change.text, // TODO: This text could be just a part of the whole file (if range is not none)
        )
        .await
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let Some(path) =
            canonical_path_from_file_uri_for_notification("did_save", &params.text_document.uri)
        else {
            return;
        };
        self.client
            .log_message(MessageType::INFO, "{refact-lsp} file saved")
            .await;
        info!("{} saved", path.display());
    }

    async fn shutdown(&self) -> Result<()> {
        info!("shutdown");
        if self.transport == LspTransport::Tcp {
            return Ok(());
        }
        self.gcx
            .ask_shutdown_sender
            .lock()
            .unwrap()
            .send("LSP SHUTDOWN".to_string())
            .unwrap();
        Ok(())
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for folder in params.event.added {
            info!("did_change_workspace_folders/add {}", folder.name);
            let Ok(path) = folder.uri.to_file_path() else {
                info!(
                    "did_change_workspace_folders/add ignored non-file URI {}",
                    folder.uri
                );
                continue;
            };
            added.push(path);
        }
        for folder in params.event.removed {
            info!("did_change_workspace_folders/delete {}", folder.name);
            let Some(path) = canonical_path_from_file_uri(&folder.uri) else {
                info!(
                    "did_change_workspace_folders/delete ignored non-file URI {}",
                    folder.uri
                );
                continue;
            };
            removed.push(path);
        }
        let (added, rejected) = self.admit_workspace_roots(added);
        self.report_rejected_workspace_roots(&rejected).await;
        let lease_change = self.gcx.lsp_workspace_lease_changes.lock().await;
        let lease_outcome = acquire_workspace_leases(&self.gcx, &added).await;
        // Same silent-drop pattern as initialize(): a folder added later must not disappear
        // without a word either.
        self.report_rejected_workspace_roots(&lease_outcome.rejected)
            .await;
        let added = lease_outcome.accepted;
        let changed = match crate::privacy::change_workspace_roots(&self.gcx, |folders| {
            apply_workspace_root_changes(folders, &added, &removed)
        })
        .await
        {
            Ok(changed) => changed,
            Err(error) => {
                release_added_workspace_leases(&self.gcx, &lease_outcome.newly_acquired);
                drop(lease_change);
                tracing::warn!(%error, "Workspace folders unchanged");
                self.client
                    .show_message(
                        MessageType::WARNING,
                        format!("Workspace folders unchanged: {error}"),
                    )
                    .await;
                return;
            }
        };
        release_workspace_leases(&self.gcx, &removed);
        drop(lease_change);
        if changed && !added.is_empty() {
            crate::recover_collaboration_runs(
                &crate::app_state::AppState::from_gcx(self.gcx.clone()).await,
                "LSP workspace folders",
            )
            .await;
        }
        if changed {
            files_in_workspace::on_workspaces_init(self.gcx.clone()).await;
            notify_workspace_changed(&self.gcx).await;
        }
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        for event in params.changes {
            if event.typ == FileChangeType::DELETED {
                let Some(cpath) = canonical_path_from_file_uri_for_notification(
                    "did_change_watched_files/delete",
                    &event.uri,
                ) else {
                    continue;
                };
                info!(
                    "UNCLEAR LSP EVENT: did_change_watched_files/delete {}",
                    cpath.display()
                );
                on_did_delete(self.gcx.clone(), &cpath).await;
            } else if event.typ == FileChangeType::CREATED {
                let Some(cpath) = canonical_path_from_file_uri_for_notification(
                    "did_change_watched_files/change",
                    &event.uri,
                ) else {
                    continue;
                };
                info!(
                    "UNCLEAR LSP EVENT: did_change_watched_files/change {}",
                    cpath.display()
                );
                // on_did_change(self.gcx.clone(), &cpath, &text).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::service::{make_service_fn, service_fn};
    use hyper::{Body, Request, Response as HyperResponse, Server};
    use serde_json::{Value, json};
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::time::timeout;

    async fn start_ping_server() -> (u16, JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Server::from_tcp(listener)
            .unwrap()
            .serve(make_service_fn(|_| async {
                Ok::<_, hyper::Error>(service_fn(|_req: Request<Body>| async {
                    Ok::<_, hyper::Error>(HyperResponse::new(Body::from("pong")))
                }))
            }));
        let handle = tokio::spawn(async move {
            if let Err(err) = server.await {
                error!("test ping server failed: {}", err);
            }
        });
        (port, handle)
    }

    async fn make_lsp_test_gcx(http_port: u16) -> Arc<GlobalContext> {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.http_port = http_port;
        gcx.http_listening.send_replace(true);
        gcx
    }

    async fn start_lsp_test_server(gcx: Arc<GlobalContext>) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(serve_lsp_tcp(listener, gcx));
        (addr, handle)
    }

    async fn wait_for_client_count(gcx: &Arc<GlobalContext>, expected: usize) {
        timeout(Duration::from_secs(2), async {
            loop {
                if gcx.lsp_tcp_client_count.load(Ordering::SeqCst) == expected {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "expected {} LSP TCP clients, got {}",
                expected,
                gcx.lsp_tcp_client_count.load(Ordering::SeqCst)
            )
        });
    }

    async fn write_lsp_message(stream: &mut TcpStream, value: Value) {
        let body = value.to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        stream.write_all(frame.as_bytes()).await.unwrap();
    }

    async fn read_lsp_message(stream: &mut TcpStream) -> Value {
        timeout(Duration::from_secs(2), async {
            let mut header = Vec::new();
            let mut byte = [0_u8; 1];
            loop {
                stream.read_exact(&mut byte).await.unwrap();
                header.push(byte[0]);
                if header.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let header = String::from_utf8(header).unwrap();
            let content_length = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap();
            let mut body = vec![0_u8; content_length];
            stream.read_exact(&mut body).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        })
        .await
        .unwrap()
    }

    async fn read_lsp_response(stream: &mut TcpStream, id: u64) -> Value {
        timeout(Duration::from_secs(2), async {
            loop {
                let message = read_lsp_message(stream).await;
                if message.get("id").and_then(Value::as_u64) == Some(id) {
                    return message;
                }
            }
        })
        .await
        .unwrap()
    }

    async fn send_initialize(stream: &mut TcpStream, id: u64) -> Value {
        write_lsp_message(
            stream,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "initialize",
                "params": {
                    "processId": null,
                    "rootUri": null,
                    "capabilities": {},
                    "workspaceFolders": null
                }
            }),
        )
        .await;
        read_lsp_response(stream, id).await
    }

    async fn send_initialized(stream: &mut TcpStream) {
        write_lsp_message(
            stream,
            json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            }),
        )
        .await;
    }

    async fn send_did_open_and_change(stream: &mut TcpStream, path: &PathBuf, text: &str) {
        let uri = Url::from_file_path(path).unwrap().to_string();
        write_lsp_message(
            stream,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "languageId": "rust",
                        "version": 1,
                        "text": "fn before() {}\n"
                    }
                }
            }),
        )
        .await;
        write_lsp_message(
            stream,
            json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "version": 2
                    },
                    "contentChanges": [{ "text": text }]
                }
            }),
        )
        .await;
    }

    async fn wait_for_document_text(gcx: &Arc<GlobalContext>, path: &PathBuf, expected: &str) {
        let canonical = crate::files_correction::canonical_path(path.to_string_lossy());
        timeout(Duration::from_secs(2), async {
            loop {
                let maybe_doc = gcx
                    .documents_state
                    .memory_document_map
                    .lock()
                    .await
                    .get(&canonical)
                    .cloned();
                if let Some(doc) = maybe_doc {
                    let doc = doc.read().await;
                    if doc
                        .doc_text
                        .as_ref()
                        .map(|text| text.to_string())
                        .as_deref()
                        == Some(expected)
                    {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn shutdown_server(gcx: Arc<GlobalContext>, handle: JoinHandle<()>) {
        gcx.shutdown_flag.store(true, Ordering::Relaxed);
        timeout(Duration::from_secs(1), handle)
            .await
            .expect("LSP test server did not stop after shutdown flag")
            .expect("LSP test server task panicked");
    }

    #[tokio::test]
    async fn lsp_tcp_serves_two_clients_concurrently() {
        let (http_port, ping_handle) = start_ping_server().await;
        let gcx = make_lsp_test_gcx(http_port).await;
        let (addr, lsp_handle) = start_lsp_test_server(gcx.clone()).await;
        let temp = tempfile::tempdir().unwrap();
        let file_a = temp.path().join("a.rs");
        let file_b = temp.path().join("b.rs");

        let mut client_a = TcpStream::connect(addr).await.unwrap();
        wait_for_client_count(&gcx, 1).await;
        let mut client_b = TcpStream::connect(addr).await.unwrap();
        wait_for_client_count(&gcx, 2).await;

        let response_b = send_initialize(&mut client_b, 2).await;
        assert_eq!(response_b.get("id").and_then(Value::as_u64), Some(2));
        assert!(response_b.get("result").is_some());
        assert!(response_b["result"]["capabilities"]
            .get("completionProvider")
            .is_none());
        send_initialized(&mut client_b).await;
        for (id, method) in [
            (90, "refact/getCompletions"),
            (91, "textDocument/completion"),
        ] {
            write_lsp_message(
                &mut client_b,
                json!({
                    "jsonrpc":"2.0", "id":id, "method":method,
                    "params":{"textDocument":{"uri":Url::from_file_path(&file_b).unwrap()},"position":{"line":0,"character":0}}
                }),
            )
            .await;
            let response = read_lsp_response(&mut client_b, id).await;
            assert_eq!(response["error"]["code"], -32601, "{response}");
        }
        send_did_open_and_change(&mut client_b, &file_b, "fn from_b() {}\n").await;
        wait_for_document_text(&gcx, &file_b, "fn from_b() {}\n").await;

        let response_a = send_initialize(&mut client_a, 1).await;
        assert_eq!(response_a.get("id").and_then(Value::as_u64), Some(1));
        assert!(response_a.get("result").is_some());
        send_initialized(&mut client_a).await;
        send_did_open_and_change(&mut client_a, &file_a, "fn from_a() {}\n").await;
        wait_for_document_text(&gcx, &file_a, "fn from_a() {}\n").await;

        drop(client_b);
        wait_for_client_count(&gcx, 1).await;
        drop(client_a);
        wait_for_client_count(&gcx, 0).await;
        shutdown_server(gcx, lsp_handle).await;
        ping_handle.abort();
    }

    #[tokio::test]
    async fn lsp_tcp_shutdown_request_does_not_stop_worker_or_listener() {
        let (http_port, ping_handle) = start_ping_server().await;
        let gcx = make_lsp_test_gcx(http_port).await;
        let (addr, lsp_handle) = start_lsp_test_server(gcx.clone()).await;

        let mut client = TcpStream::connect(addr).await.unwrap();
        wait_for_client_count(&gcx, 1).await;
        let response = send_initialize(&mut client, 1).await;
        assert!(response.get("result").is_some());
        send_initialized(&mut client).await;
        write_lsp_message(
            &mut client,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "shutdown",
            }),
        )
        .await;
        let shutdown_response = read_lsp_response(&mut client, 2).await;
        assert!(
            shutdown_response.get("error").is_none(),
            "shutdown response should not be an error: {shutdown_response}"
        );
        write_lsp_message(
            &mut client,
            json!({
                "jsonrpc": "2.0",
                "method": "exit"
            }),
        )
        .await;
        drop(client);
        wait_for_client_count(&gcx, 0).await;

        assert!(!gcx.shutdown_flag.load(Ordering::Relaxed));
        let mut next_client = TcpStream::connect(addr).await.unwrap();
        wait_for_client_count(&gcx, 1).await;
        let next_response = send_initialize(&mut next_client, 3).await;
        assert_eq!(next_response.get("id").and_then(Value::as_u64), Some(3));
        assert!(next_response.get("result").is_some());
        drop(next_client);
        wait_for_client_count(&gcx, 0).await;

        shutdown_server(gcx, lsp_handle).await;
        ping_handle.abort();
    }

    struct LspLocksDirGuard {
        previous: Option<std::ffi::OsString>,
        _dir: tempfile::TempDir,
    }

    impl LspLocksDirGuard {
        fn set() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let previous = std::env::var_os(crate::host::lock::ENGINE_LOCKS_DIR_ENV);
            std::env::set_var(crate::host::lock::ENGINE_LOCKS_DIR_ENV, dir.path());
            Self {
                previous,
                _dir: dir,
            }
        }
    }

    impl Drop for LspLocksDirGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(crate::host::lock::ENGINE_LOCKS_DIR_ENV, value),
                None => std::env::remove_var(crate::host::lock::ENGINE_LOCKS_DIR_ENV),
            }
        }
    }

    async fn make_lease_test_gcx(allow_shared_workspace: bool) -> Arc<GlobalContext> {
        let mut gcx = crate::global_context::tests::make_test_gcx().await;
        Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .allow_shared_workspace = allow_shared_workspace;
        gcx
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn lsp_workspace_admission_rejects_managed_alias_for_every_root_field() {
        use futures::StreamExt;

        let _locks = LspLocksDirGuard::set();
        let gcx = make_lease_test_gcx(false).await;
        let ordinary = gcx.cache_dir.join("ordinary-project");
        std::fs::create_dir_all(ordinary.join(".refact")).unwrap();
        std::fs::write(
            ordinary.join(".refact/privacy.yaml"),
            "blocked: [secret.txt]\n",
        )
        .unwrap();
        let alias = gcx.cache_dir.join("worktrees/0123456789abcdef/linked");
        crate::privacy::scope_refusal_tests::link_workspace_dir(&ordinary, &alias);
        let alias_uri = Url::from_directory_path(&alias).unwrap();
        let folder = WorkspaceFolder {
            uri: alias_uri.clone(),
            name: "linked".into(),
        };
        let (service, mut socket) = LspService::new(|client| LspBackend {
            gcx: gcx.clone(),
            client,
            transport: LspTransport::Stdio,
        });
        let notifications = tokio::spawn(async move { while socket.next().await.is_some() {} });
        let backend = service.inner();

        #[allow(deprecated)]
        let variants = [
            InitializeParams {
                workspace_folders: Some(vec![folder.clone()]),
                ..Default::default()
            },
            InitializeParams {
                root_uri: Some(alias_uri),
                ..Default::default()
            },
            InitializeParams {
                root_path: Some(alias.to_string_lossy().into_owned()),
                ..Default::default()
            },
        ];
        for params in variants {
            backend.initialize(params).await.unwrap();
            assert!(gcx
                .documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .is_empty());
            assert!(gcx
                .privacy_policy_load
                .read()
                .unwrap()
                .project_paths
                .is_empty());
        }
        backend
            .did_change_workspace_folders(DidChangeWorkspaceFoldersParams {
                event: WorkspaceFoldersChangeEvent {
                    added: vec![folder],
                    removed: vec![],
                },
            })
            .await;
        assert!(gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .is_empty());
        assert!(gcx
            .privacy_policy_load
            .read()
            .unwrap()
            .project_paths
            .is_empty());
        notifications.abort();
    }

    /// An IDE that connects after startup brings its own roots: thread runs an earlier engine
    /// left there are recovered once the roots are accepted, and only when new roots arrive.
    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn late_ide_roots_recover_thread_runs_when_new_roots_are_accepted() {
        use futures::StreamExt;

        let _locks = LspLocksDirGuard::set();
        let gcx = make_lease_test_gcx(false).await;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let folder = |dir: &tempfile::TempDir, name: &str| WorkspaceFolder {
            uri: Url::from_directory_path(dir.path()).unwrap(),
            name: name.into(),
        };
        let (service, mut socket) = LspService::new(|client| LspBackend {
            gcx: gcx.clone(),
            client,
            transport: LspTransport::Stdio,
        });
        let notifications = tokio::spawn(async move { while socket.next().await.is_some() {} });
        let backend = service.inner();
        let origins = Arc::new(std::sync::Mutex::new(Vec::new()));
        let initialize = |folders: Vec<WorkspaceFolder>| InitializeParams {
            workspace_folders: Some(folders),
            ..Default::default()
        };
        let change = |added: Vec<WorkspaceFolder>, removed: Vec<WorkspaceFolder>| {
            DidChangeWorkspaceFoldersParams {
                event: WorkspaceFoldersChangeEvent {
                    added,
                    removed,
                },
            }
        };
        crate::RECOVERY_ORIGINS
            .scope(origins.clone(), async {
                backend
                    .initialize(initialize(vec![folder(&first, "first")]))
                    .await
                    .unwrap();
                assert_eq!(*origins.lock().unwrap(), ["LSP initialize"]);
                // A second client with the same roots changes nothing to recover.
                backend
                    .initialize(initialize(vec![folder(&first, "first")]))
                    .await
                    .unwrap();
                backend
                    .did_change_workspace_folders(change(vec![folder(&second, "second")], vec![]))
                    .await;
                assert_eq!(
                    *origins.lock().unwrap(),
                    ["LSP initialize", "LSP workspace folders"]
                );
                // Removing a root or clearing every root brings no project to recover.
                backend
                    .did_change_workspace_folders(change(vec![], vec![folder(&second, "second")]))
                    .await;
                backend.initialize(initialize(vec![])).await.unwrap();
            })
            .await;
        assert_eq!(
            *origins.lock().unwrap(),
            ["LSP initialize", "LSP workspace folders"]
        );
        assert!(gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .is_empty());
        notifications.abort();
    }

    /// The whole point of the fix: a busy root must come back as `rejected`, not vanish.
    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn lsp_busy_workspace_root_is_reported_not_silently_dropped() {
        let _locks = LspLocksDirGuard::set();
        let gcx = make_lease_test_gcx(false).await;
        let free = tempfile::tempdir().unwrap();
        let busy = tempfile::tempdir().unwrap();
        let free_root = crate::files_correction::canonical_path(free.path().to_string_lossy());
        let busy_root = crate::files_correction::canonical_path(busy.path().to_string_lossy());
        let blocker = crate::host::lock::try_acquire_workspace_lease(
            &workspace_lease_root(&gcx, &busy_root),
            &crate::host::lock::WorkspaceLeaseInfo::for_current_process(9101, 9102, "refact-lsp"),
        )
        .unwrap();

        let outcome = acquire_workspace_leases(&gcx, &[free_root.clone(), busy_root.clone()]).await;

        assert_eq!(outcome.accepted, vec![free_root]);
        assert_eq!(outcome.rejected.len(), 1, "busy root must be reported");
        let rejection = &outcome.rejected[0];
        assert_eq!(rejection.root, busy_root);
        let WorkspaceRootRejection::Busy {
            holder,
        } = &rejection.reason
        else {
            panic!("expected a busy rejection, got {:?}", rejection.reason);
        };
        assert!(
            holder.contains(&format!("pid {}", std::process::id()))
                && holder.contains("http port 9101"),
            "holder must identify the engine that already serves the folder: {holder}"
        );
        drop(blocker);
    }

    /// `--allow-shared-workspace` keeps its old behaviour exactly: the root is served and nothing
    /// is reported to the client.
    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn lsp_allow_shared_workspace_still_accepts_a_busy_root() {
        let _locks = LspLocksDirGuard::set();
        let gcx = make_lease_test_gcx(true).await;
        let busy = tempfile::tempdir().unwrap();
        let busy_root = crate::files_correction::canonical_path(busy.path().to_string_lossy());
        let blocker = crate::host::lock::try_acquire_workspace_lease(
            &workspace_lease_root(&gcx, &busy_root),
            &crate::host::lock::WorkspaceLeaseInfo::for_current_process(9301, 9302, "refact-lsp"),
        )
        .unwrap();

        let outcome = acquire_workspace_leases(&gcx, std::slice::from_ref(&busy_root)).await;

        assert_eq!(outcome.accepted, vec![busy_root]);
        assert!(outcome.rejected.is_empty());
        drop(blocker);
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn automatic_http_port_is_discoverable_for_lsp_roots_added_after_startup() {
        let _locks = LspLocksDirGuard::set();
        let temp = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let cmd = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmd.workspace_folder.clear();
        cmd.http_host = Some("127.0.0.1".to_owned());
        assert!(crate::http::requested(cmd));
        assert_eq!(gcx.local_http_port(), 0);
        let mut ready = gcx.http_listening.subscribe();
        let (stop, stopped) = std::sync::mpsc::channel();
        let server = tokio_util::task::AbortOnDropHandle::new(crate::http::start_server(
            gcx.clone(),
            stopped,
            false,
        ));
        timeout(Duration::from_secs(10), ready.wait_for(|v| *v))
            .await
            .unwrap()
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = crate::files_correction::canonical_path(root.path().to_string_lossy());
        let acquired = acquire_workspace_leases(&gcx, std::slice::from_ref(&path)).await;
        assert_eq!(acquired.accepted, [path.clone()]);
        let port = crate::http::https::standalone_control_port(&path)
            .unwrap()
            .unwrap();
        assert_ne!(port, 0);
        assert_eq!(gcx.local_http_port(), port);
        let local = format!("http://127.0.0.1:{port}");
        let status = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("{local}/_refact/network"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(status["local_url"], local);
        let url = url::Url::parse(status["url"].as_str().unwrap()).unwrap();
        assert_eq!(url.scheme(), "https");
        assert_ne!(url.port_or_known_default().unwrap(), port);
        release_workspace_leases(&gcx, &[path]);
        stop.send("test".to_owned()).unwrap();
        timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// Lease semantics are unchanged: a free root is still taken exclusively, and re-asking for a
    /// root this engine already holds is still accepted rather than reported as busy against
    /// itself.
    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn lsp_free_workspace_root_is_accepted_and_held() {
        let _locks = LspLocksDirGuard::set();
        let gcx = make_lease_test_gcx(false).await;
        let free = tempfile::tempdir().unwrap();
        let free_root = crate::files_correction::canonical_path(free.path().to_string_lossy());

        let outcome = acquire_workspace_leases(&gcx, std::slice::from_ref(&free_root)).await;
        assert_eq!(outcome.accepted, vec![free_root.clone()]);
        assert!(outcome.rejected.is_empty());
        assert!(
            crate::host::lock::probe_workspace_lease(&workspace_lease_root(&gcx, &free_root))
                .is_some(),
            "the lease must actually be held"
        );

        let again = acquire_workspace_leases(&gcx, std::slice::from_ref(&free_root)).await;
        assert_eq!(again.accepted, vec![free_root.clone()]);
        assert!(again.rejected.is_empty());

        release_workspace_leases(&gcx, std::slice::from_ref(&free_root));
        assert!(
            crate::host::lock::probe_workspace_lease(&workspace_lease_root(&gcx, &free_root))
                .is_none()
        );
    }
}

async fn build_lsp_service(
    gcx: Arc<GlobalContext>,
    transport: LspTransport,
) -> (LspService<LspBackend>, ClientSocket) {
    let (lsp_service, socket) = LspService::build(move |client| LspBackend {
        gcx: gcx.clone(),
        client,
        transport,
    })
    .custom_method("refact/setActiveDocument", LspBackend::set_active_document)
    .finish();
    (lsp_service, socket)
}

async fn serve_lsp_tcp(listener: TcpListener, gcx: Arc<GlobalContext>) {
    let mut shutdown_poll = tokio::time::interval(Duration::from_millis(200));
    let mut connection_tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown_poll.tick() => {
                if gcx.shutdown_flag.load(Ordering::Relaxed) {
                    break;
                }
            }
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, addr)) => {
                        info!("LSP new client connection from {}", addr);
                        let guard = LspTcpClientGuard::new(gcx.clone());
                        let gcx_for_client = gcx.clone();
                        connection_tasks.spawn(async move {
                            let _guard = guard;
                            let (read, write) = tokio::io::split(stream);
                            let (lsp_service, socket) = build_lsp_service(gcx_for_client, LspTransport::Tcp).await;
                            tower_lsp::Server::new(read, write, socket)
                                .serve(lsp_service)
                                .await;
                            info!("LSP client connection from {} ended", addr);
                        });
                    }
                    Err(e) => {
                        error!("Error accepting client connection: {}", e);
                    }
                }
            }
        }
        drain_finished_lsp_tasks(&mut connection_tasks);
    }
    connection_tasks.abort_all();
    while connection_tasks.join_next().await.is_some() {}
}

fn drain_finished_lsp_tasks(connection_tasks: &mut JoinSet<()>) {
    while let Some(result) = connection_tasks.try_join_next() {
        if let Err(err) = result {
            error!("LSP client task failed: {}", err);
        }
    }
}

pub async fn spawn_lsp_task(
    gcx: Arc<GlobalContext>,
    cmdline: CommandLine,
) -> Option<JoinHandle<()>> {
    if cmdline.lsp_stdin_stdout == 0 && cmdline.lsp_port > 0 {
        let gcx_t = gcx.clone();
        let addr: std::net::SocketAddr = ([127, 0, 0, 1], cmdline.lsp_port).into();
        return Some(tokio::spawn(async move {
            let listener_maybe = TcpListener::bind(&addr).await;
            if listener_maybe.is_err() {
                let _ = write!(
                    std::io::stderr(),
                    "PORT_BUSY\n{}: {}\n",
                    addr,
                    listener_maybe.unwrap_err()
                );
                gcx_t
                    .ask_shutdown_sender
                    .lock()
                    .unwrap()
                    .send("LSP PORT_BUSY".to_string())
                    .unwrap();
                return;
            }
            let listener = listener_maybe.unwrap();
            info!("LSP listening on {}", listener.local_addr().unwrap());
            crate::daemon_link::lsp_bound(&gcx_t);
            serve_lsp_tcp(listener, gcx_t.clone()).await;
        }));
    }

    if cmdline.lsp_stdin_stdout != 0 && cmdline.lsp_port == 0 {
        let gcx_t = gcx.clone();
        return Some(tokio::spawn(async move {
            let stdin = tokio::io::stdin();
            let stdout = tokio::io::stdout();
            let (lsp_service, socket) = build_lsp_service(gcx_t.clone(), LspTransport::Stdio).await;
            tower_lsp::Server::new(stdin, stdout, socket)
                .serve(lsp_service)
                .await;
            info!("LSP loop exit");
            match gcx_t.ask_shutdown_sender.lock() {
                Ok(sender) => {
                    if let Err(err) = sender.send("going-down-because-lsp-exited".to_string()) {
                        error!("Failed to send shutdown message: {}", err);
                    }
                }
                Err(err) => {
                    error!("Failed to lock ask_shutdown_sender: {}", err);
                }
            }
        }));
    }

    None
}
